// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.jdbc;

import java.sql.BatchUpdateException;
import java.sql.Blob;
import java.sql.CallableStatement;
import java.sql.Clob;
import java.sql.Connection;
import java.sql.DatabaseMetaData;
import java.sql.NClob;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.SQLClientInfoException;
import java.sql.SQLDataException;
import java.sql.SQLException;
import java.sql.SQLFeatureNotSupportedException;
import java.sql.SQLIntegrityConstraintViolationException;
import java.sql.SQLInvalidAuthorizationSpecException;
import java.sql.SQLNonTransientConnectionException;
import java.sql.SQLRecoverableException;
import java.sql.SQLSyntaxErrorException;
import java.sql.SQLTimeoutException;
import java.sql.SQLTransactionRollbackException;
import java.sql.SQLWarning;
import java.sql.SQLXML;
import java.sql.Savepoint;
import java.sql.Statement;
import java.sql.Struct;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Properties;
import java.util.Set;
import java.util.concurrent.Executor;
import org.nucleusdb.Column;
import org.nucleusdb.NucleusClient;
import org.nucleusdb.NucleusException;
import org.nucleusdb.Result;

/**
 * A JDBC connection: one {@link NucleusClient} session. Outside auto-commit a transaction
 * block starts (BEGIN) before the first statement after a commit or rollback, as JDBC drivers
 * do. Not for use by two threads at once (a pool hands it to one at a time).
 */
public final class NucleusConnection implements Connection {
    private final NucleusClient client;
    private final String url;
    private final String user;
    private final String database;
    private boolean closed;
    private boolean autoCommit = true;
    private boolean readOnly;
    private int isolation = TRANSACTION_REPEATABLE_READ;
    private int holdability = ResultSet.HOLD_CURSORS_OVER_COMMIT;
    private int networkTimeout;
    private int statementTimeout = -1;
    private int savepoints;
    private NucleusResultSet streaming;
    private final Set<NucleusStatement> statements = java.util.Collections.newSetFromMap(new IdentityHashMap<>());
    private final Properties clientInfo = new Properties();
    private Map<String, Class<?>> typeMap = new HashMap<>();

    NucleusConnection(NucleusClient client, String url, String user, String database, String timeZone) {
        this.client = client;
        this.url = url;
        this.user = user;
        this.database = database;
        // The session's zone is the JVM's, as a timestamp parameter (a local time) means it.
        if (timeZone != null && !timeZone.isEmpty() && !timeZone.equalsIgnoreCase("server")) {
            try {
                client.query("SET TIME ZONE '" + timeZone.replace("'", "''") + "'");
            } catch (NucleusException e) {
                // a zone the server does not know: it keeps UTC
            }
        }
    }

    /** The driver's client, for what JDBC has no word for (documents, streams, sync). */
    public NucleusClient client() throws SQLException {
        open();
        return client;
    }

    void open() throws SQLException {
        if (closed) throw new SQLNonTransientConnectionException("the connection is closed", "08003");
    }

    static SQLException sqlError(NucleusException e) {
        String code = e.code() == null ? "XX000" : e.code();
        String message = e.getMessage();
        String suffix = " (" + code + ")";
        if (message != null && message.endsWith(suffix)) message = message.substring(0, message.length() - suffix.length());
        if (e.hint() != null) message += "\n  Hint: " + e.hint();
        String cls = code.length() >= 2 ? code.substring(0, 2) : code;
        if (code.equals("08006") || code.equals("08001")) return new SQLRecoverableException(message, code, e);
        if (code.equals("57014")) return new SQLTimeoutException(message, code, e);
        return switch (cls) {
            case "23" -> new SQLIntegrityConstraintViolationException(message, code, e);
            case "42" -> new SQLSyntaxErrorException(message, code, e);
            case "08" -> new SQLNonTransientConnectionException(message, code, e);
            case "40" -> new SQLTransactionRollbackException(message, code, e);
            case "22" -> new SQLDataException(message, code, e);
            case "0A" -> new SQLFeatureNotSupportedException(message, code, e);
            case "28" -> new SQLInvalidAuthorizationSpecException(message, code, e);
            default -> new SQLException(message, code, e);
        };
    }

    // Statements run through these.

    /** Before a statement: the rows still streaming read whole; BEGIN outside auto-commit. */
    void beforeStatement(String text) throws SQLException {
        if (streaming != null) {
            NucleusResultSet rs = streaming;
            streaming = null;
            rs.detach();
        }
        if (!autoCommit && client.status() == NucleusClient.Status.IDLE && !controlsTransaction(text)) {
            begin();
        }
    }

    void afterStatement() {}

    private void begin() throws SQLException {
        StringBuilder b = new StringBuilder("BEGIN");
        if (isolation == TRANSACTION_SERIALIZABLE) b.append(" ISOLATION LEVEL SERIALIZABLE");
        if (readOnly) b.append(" READ ONLY");
        run(b.toString());
    }

    private static boolean controlsTransaction(String text) {
        String t = text.stripLeading().toLowerCase(Locale.ROOT);
        return t.startsWith("begin") || t.startsWith("start transaction") || t.startsWith("commit")
                || t.startsWith("rollback") || t.startsWith("end") || t.startsWith("abort");
    }

    /** Runs a statement of the driver's own. */
    private Result run(String sql) throws SQLException {
        if (streaming != null) {
            NucleusResultSet rs = streaming;
            streaming = null;
            rs.detach();
        }
        try {
            return client.query(sql);
        } catch (NucleusException e) {
            throw sqlError(e);
        }
    }

    void streaming(NucleusResultSet rs) {
        streaming = rs;
    }

    void streamDone(NucleusResultSet rs) {
        if (streaming == rs) streaming = null;
    }

    void forget(NucleusStatement s) {
        statements.remove(s);
    }

    long[] batch(List<NucleusClient.Statement> batch) throws SQLException {
        return batch(batch, null, null);
    }

    /**
     * Runs {@code batch} pipelined: each one's count. With {@code keys}, the rows each returned
     * are added to it, their columns to {@code columns}. The first failure throws, with the
     * counts of those before it.
     */
    long[] batch(List<NucleusClient.Statement> batch, List<List<Object>> keys, List<Column> columns)
            throws SQLException {
        open();
        if (batch.isEmpty()) return new long[0];
        beforeStatement("");
        List<NucleusClient.Reply> replies;
        try {
            replies = client.pipeline(batch);
        } catch (NucleusException e) {
            throw sqlError(e);
        }
        long[] counts = new long[replies.size()];
        for (int i = 0; i < replies.size(); i++) {
            NucleusClient.Reply r = replies.get(i);
            if (r.error() != null) {
                SQLException cause = sqlError(r.error());
                throw new BatchUpdateException(cause.getMessage(), cause.getSQLState(), 0,
                        Arrays.copyOf(counts, i), cause);
            }
            counts[i] = r.result().count();
            if (keys != null) {
                if (columns.isEmpty()) columns.addAll(r.result().columns());
                keys.addAll(r.result().rows());
            }
        }
        return counts;
    }

    void statementTimeout(int seconds) throws SQLException {
        if (seconds == statementTimeout) return;
        run("SET statement_timeout = '" + seconds + "s'");
        statementTimeout = seconds;
    }

    // Statements.

    private <T extends NucleusStatement> T track(T s) {
        statements.add(s);
        return s;
    }

    @Override
    public Statement createStatement() throws SQLException {
        return createStatement(ResultSet.TYPE_FORWARD_ONLY, ResultSet.CONCUR_READ_ONLY);
    }

    @Override
    public Statement createStatement(int type, int concurrency) throws SQLException {
        open();
        check(type, concurrency);
        return track(new NucleusStatement(this, type));
    }

    @Override
    public Statement createStatement(int type, int concurrency, int holdability) throws SQLException {
        return createStatement(type, concurrency);
    }

    private static void check(int type, int concurrency) throws SQLException {
        if (concurrency != ResultSet.CONCUR_READ_ONLY) {
            throw new SQLFeatureNotSupportedException("result sets are read only");
        }
        if (type == ResultSet.TYPE_SCROLL_SENSITIVE) {
            throw new SQLFeatureNotSupportedException("result sets are not scroll-sensitive");
        }
    }

    @Override
    public PreparedStatement prepareStatement(String sql) throws SQLException {
        return prepareStatement(sql, ResultSet.TYPE_FORWARD_ONLY, ResultSet.CONCUR_READ_ONLY);
    }

    @Override
    public PreparedStatement prepareStatement(String sql, int type, int concurrency) throws SQLException {
        open();
        check(type, concurrency);
        return track(new NucleusPreparedStatement(this, sql, type, null, false));
    }

    @Override
    public PreparedStatement prepareStatement(String sql, int type, int concurrency, int holdability) throws SQLException {
        return prepareStatement(sql, type, concurrency);
    }

    @Override
    public PreparedStatement prepareStatement(String sql, int autoGeneratedKeys) throws SQLException {
        open();
        return track(new NucleusPreparedStatement(this, sql, ResultSet.TYPE_FORWARD_ONLY, null,
                autoGeneratedKeys == Statement.RETURN_GENERATED_KEYS));
    }

    @Override
    public PreparedStatement prepareStatement(String sql, int[] columnIndexes) throws SQLException {
        throw new SQLFeatureNotSupportedException("generated keys by column index: name the columns");
    }

    @Override
    public PreparedStatement prepareStatement(String sql, String[] columnNames) throws SQLException {
        open();
        return track(new NucleusPreparedStatement(this, sql, ResultSet.TYPE_FORWARD_ONLY, columnNames, true));
    }

    @Override
    public CallableStatement prepareCall(String sql) throws SQLException {
        throw new SQLFeatureNotSupportedException("callable statements: run SELECT f(…) with a PreparedStatement");
    }

    @Override
    public CallableStatement prepareCall(String sql, int type, int concurrency) throws SQLException {
        return prepareCall(sql);
    }

    @Override
    public CallableStatement prepareCall(String sql, int type, int concurrency, int holdability) throws SQLException {
        return prepareCall(sql);
    }

    @Override
    public String nativeSQL(String sql) throws SQLException {
        open();
        return Sql.parse(sql, true).text;
    }

    // Transactions.

    @Override
    public void setAutoCommit(boolean on) throws SQLException {
        open();
        if (on == autoCommit) return;
        // Turning it on commits the transaction in progress.
        if (on && client.status() != NucleusClient.Status.IDLE) commitBlock();
        autoCommit = on;
    }

    @Override
    public boolean getAutoCommit() throws SQLException {
        open();
        return autoCommit;
    }

    @Override
    public void commit() throws SQLException {
        open();
        if (autoCommit) throw new SQLException("cannot commit in auto-commit mode", "25000");
        commitBlock();
    }

    private void commitBlock() throws SQLException {
        if (client.status() == NucleusClient.Status.IDLE) return;
        Result r = run("COMMIT");
        savepoints = 0;
        if ("ROLLBACK".equalsIgnoreCase(r.command())) {
            throw new SQLTransactionRollbackException(
                    "the transaction had failed: COMMIT rolled it back", "40000");
        }
    }

    @Override
    public void rollback() throws SQLException {
        open();
        if (autoCommit) throw new SQLException("cannot roll back in auto-commit mode", "25000");
        if (client.status() != NucleusClient.Status.IDLE) run("ROLLBACK");
        savepoints = 0;
    }

    @Override
    public Savepoint setSavepoint() throws SQLException {
        return savepoint(null);
    }

    @Override
    public Savepoint setSavepoint(String name) throws SQLException {
        if (name == null) throw new SQLException("a savepoint's name is not null", "22023");
        return savepoint(name);
    }

    private Savepoint savepoint(String name) throws SQLException {
        open();
        if (autoCommit) throw new SQLException("savepoints are in transactions: turn auto-commit off", "25000");
        beforeStatement("");
        int id = ++savepoints;
        NucleusSavepoint sp = new NucleusSavepoint(id, name);
        run("SAVEPOINT " + sp.sqlName());
        return sp;
    }

    @Override
    public void rollback(Savepoint savepoint) throws SQLException {
        open();
        run("ROLLBACK TO SAVEPOINT " + NucleusSavepoint.of(savepoint).sqlName());
    }

    @Override
    public void releaseSavepoint(Savepoint savepoint) throws SQLException {
        open();
        run("RELEASE SAVEPOINT " + NucleusSavepoint.of(savepoint).sqlName());
    }

    @Override
    public void setTransactionIsolation(int level) throws SQLException {
        open();
        if (client.status() != NucleusClient.Status.IDLE) {
            throw new SQLException("the isolation level cannot change inside a transaction", "25001");
        }
        int now = level == TRANSACTION_SERIALIZABLE ? TRANSACTION_SERIALIZABLE : TRANSACTION_REPEATABLE_READ;
        if (level == TRANSACTION_NONE) throw new SQLException("nucleus always has transactions", "22023");
        if (now != isolation) {
            // Auto-commit's single statements too.
            run("SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL "
                    + (now == TRANSACTION_SERIALIZABLE ? "SERIALIZABLE" : "REPEATABLE READ"));
        }
        // Read committed and read uncommitted are taken up to snapshot isolation.
        isolation = now;
    }

    @Override
    public int getTransactionIsolation() throws SQLException {
        open();
        return isolation;
    }

    @Override
    public void setReadOnly(boolean on) throws SQLException {
        open();
        if (client.status() != NucleusClient.Status.IDLE) {
            throw new SQLException("read-only cannot change inside a transaction", "25001");
        }
        readOnly = on;
    }

    @Override
    public boolean isReadOnly() throws SQLException {
        open();
        return readOnly;
    }

    // The connection.

    @Override
    public void close() throws SQLException {
        if (closed) return;
        for (NucleusStatement s : new ArrayList<>(statements)) {
            try {
                s.close();
            } catch (SQLException ignored) {
                // closing anyway
            }
        }
        closed = true;
        client.close();
    }

    @Override
    public boolean isClosed() {
        return closed;
    }

    @Override
    public boolean isValid(int timeout) throws SQLException {
        if (timeout < 0) throw new SQLException("a timeout is not negative", "22023");
        if (closed) return false;
        if (client.status() == NucleusClient.Status.FAILED) return true;
        try {
            run("SELECT 1");
            return true;
        } catch (SQLException e) {
            return false;
        }
    }

    @Override
    public void abort(Executor executor) throws SQLException {
        if (closed) return;
        closed = true;
        client.close();
    }

    @Override
    public void setNetworkTimeout(Executor executor, int milliseconds) throws SQLException {
        open();
        if (milliseconds < 0) throw new SQLException("a timeout is not negative", "22023");
        networkTimeout = milliseconds;
    }

    @Override
    public int getNetworkTimeout() throws SQLException {
        open();
        return networkTimeout;
    }

    @Override
    public DatabaseMetaData getMetaData() throws SQLException {
        open();
        return new NucleusDatabaseMetaData(this);
    }

    String url() { return url; }
    String user() { return user; }
    String database() { return database; }
    String serverVersion() { return client.serverVersion(); }

    /** Runs a catalog query for the metadata (outside the caller's transaction it would be in). */
    Result catalog(String sql, Object... params) throws SQLException {
        open();
        beforeStatement(sql);
        try {
            return client.query(sql, params);
        } catch (NucleusException e) {
            throw sqlError(e);
        }
    }

    @Override public void setCatalog(String catalog) throws SQLException { open(); }
    @Override public String getCatalog() throws SQLException { open(); return database; }
    @Override public void setSchema(String schema) throws SQLException { open(); }
    @Override public String getSchema() throws SQLException { open(); return "public"; }
    @Override public SQLWarning getWarnings() throws SQLException { open(); return null; }
    @Override public void clearWarnings() throws SQLException { open(); }
    @Override public Map<String, Class<?>> getTypeMap() throws SQLException { open(); return typeMap; }
    @Override public void setTypeMap(Map<String, Class<?>> map) throws SQLException { open(); typeMap = map == null ? new HashMap<>() : map; }

    @Override
    public void setHoldability(int holdability) throws SQLException {
        open();
        this.holdability = holdability;
    }

    @Override
    public int getHoldability() throws SQLException {
        open();
        return holdability;
    }

    @Override
    public java.sql.Array createArrayOf(String typeName, Object[] elements) throws SQLException {
        open();
        return new NucleusArray(typeName, elements == null ? List.of() : Arrays.asList(elements));
    }

    @Override
    public Clob createClob() throws SQLException {
        throw new SQLFeatureNotSupportedException("Clob: text values are set as strings");
    }

    @Override
    public Blob createBlob() throws SQLException {
        throw new SQLFeatureNotSupportedException("Blob: bytea values are set as byte arrays");
    }

    @Override
    public NClob createNClob() throws SQLException {
        throw new SQLFeatureNotSupportedException("NClob");
    }

    @Override
    public SQLXML createSQLXML() throws SQLException {
        throw new SQLFeatureNotSupportedException("SQLXML");
    }

    @Override
    public Struct createStruct(String typeName, Object[] attributes) throws SQLException {
        throw new SQLFeatureNotSupportedException("Struct");
    }

    @Override
    public void setClientInfo(String name, String value) throws SQLClientInfoException {
        if (value == null) clientInfo.remove(name);
        else clientInfo.setProperty(name, value);
    }

    @Override
    public void setClientInfo(Properties properties) throws SQLClientInfoException {
        clientInfo.clear();
        if (properties != null) clientInfo.putAll(properties);
    }

    @Override
    public String getClientInfo(String name) throws SQLException {
        open();
        return clientInfo.getProperty(name);
    }

    @Override
    public Properties getClientInfo() throws SQLException {
        open();
        Properties p = new Properties();
        p.putAll(clientInfo);
        return p;
    }

    @Override
    public <T> T unwrap(Class<T> iface) throws SQLException {
        if (iface.isInstance(this)) return iface.cast(this);
        if (iface.isInstance(client)) return iface.cast(client);
        throw new SQLException("not a wrapper of " + iface.getName(), "22023");
    }

    @Override
    public boolean isWrapperFor(Class<?> iface) {
        return iface.isInstance(this) || iface.isInstance(client);
    }

    /** A savepoint: a name of its own (nc_sp_1, …) or the one given. */
    private record NucleusSavepoint(int id, String name) implements Savepoint {
        String sqlName() {
            return name == null ? "nc_sp_" + id : '"' + name.replace("\"", "\"\"") + '"';
        }

        static NucleusSavepoint of(Savepoint s) throws SQLException {
            if (s instanceof NucleusSavepoint n) return n;
            throw new SQLException("not this connection's savepoint", "3B001");
        }

        @Override
        public int getSavepointId() throws SQLException {
            if (name != null) throw new SQLException("a named savepoint has no id", "3B001");
            return id;
        }

        @Override
        public String getSavepointName() throws SQLException {
            if (name == null) throw new SQLException("an unnamed savepoint has no name", "3B001");
            return name;
        }
    }
}
