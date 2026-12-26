// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.jdbc;

import java.sql.Connection;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.SQLFeatureNotSupportedException;
import java.sql.SQLWarning;
import java.sql.Statement;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import org.nucleusdb.Column;
import org.nucleusdb.NucleusClient;
import org.nucleusdb.NucleusException;
import org.nucleusdb.Result;

/** A statement: its text run as it is (its {@code ?} not parameters). */
public class NucleusStatement implements Statement {
    final NucleusConnection connection;
    private final int resultType;
    private boolean closed;
    private boolean closeOnCompletion;
    private int fetchSize;
    private int maxRows;
    private int queryTimeout;
    private boolean escapes = true;
    /** The results of the last execution, the current one first. */
    private final List<Object> results = new ArrayList<>();
    private NucleusResultSet current;
    /** What cancels the last execution (nothing, once it has ended); null before the first. */
    private volatile NucleusClient.CancelToken running;
    private long updateCount = -1;
    private ResultSet generated;
    private final List<String> batch = new ArrayList<>();

    NucleusStatement(NucleusConnection connection, int resultType) {
        this.connection = connection;
        this.resultType = resultType;
    }

    NucleusConnection connection() {
        return connection;
    }

    void open() throws SQLException {
        if (closed) throw new SQLException("the statement is closed", "55000");
        connection.open();
    }

    /** {@code sql} with JDBC's escapes written out (no parameters). */
    String plain(String sql) throws SQLException {
        Sql s = Sql.parse(sql, escapes);
        if (s.params > 0) {
            throw new SQLException("a Statement takes no parameters: use a PreparedStatement for ?", "42P02");
        }
        return s.text;
    }

    /**
     * Runs {@code text} with {@code params}: its results kept (the first current). Streams the
     * rows of a single query when there is a fetch size and a transaction to hold them in.
     */
    void run(String text, Object[] params, boolean wantKeys) throws SQLException {
        clearResults();
        NucleusClient c = connection.client();
        connection.beforeStatement(text);
        try {
            if (fetchSize > 0 && !wantKeys && !connection.getAutoCommit() && single(text)) {
                running = c.cancelToken();
                NucleusClient.Cursor cursor = c.cursor(fetchSize, text, params);
                cursor.hasNext(); // the columns arrive before the rows
                List<Column> cols = cursor.columns();
                if (!cols.isEmpty()) {
                    NucleusResultSet rs = new NucleusResultSet(this, cols, cursor, cursor, maxRows);
                    connection.streaming(rs);
                    results.add(rs);
                    advance();
                    return;
                }
                // No rows: a command.
                cursor.close();
                results.add(cursor.count() < 0 ? -1L : cursor.count());
                advance();
                return;
            }
            running = c.cancelToken();
            List<Result> all = c.queryAll(text, params);
            connection.afterStatement();
            for (Result r : all) {
                if (wantKeys && !r.columns().isEmpty()) {
                    generated = new NucleusResultSet(this, r.columns(), r.rows(), ResultSet.TYPE_SCROLL_INSENSITIVE);
                    results.add(r.count());
                } else if (!r.columns().isEmpty() || returnsRows(r)) {
                    List<List<Object>> rows = r.rows();
                    if (maxRows > 0 && rows.size() > maxRows) rows = rows.subList(0, maxRows);
                    results.add(new NucleusResultSet(this, r.columns(), rows, resultType));
                } else {
                    results.add(r.count());
                }
            }
            advance();
        } catch (NucleusException e) {
            connection.afterStatement();
            throw NucleusConnection.sqlError(e);
        }
    }

    private static boolean returnsRows(Result r) {
        String cmd = r.command().toUpperCase(Locale.ROOT);
        return cmd.equals("SELECT") || cmd.equals("SHOW") || cmd.equals("EXPLAIN") || cmd.equals("VALUES");
    }

    /** Whether {@code text} is one statement (no {@code ;} but a last one, outside quotes). */
    private static boolean single(String text) {
        String t = text.strip();
        if (t.endsWith(";")) t = t.substring(0, t.length() - 1);
        boolean q = false, d = false;
        for (int i = 0; i < t.length(); i++) {
            char ch = t.charAt(i);
            if (ch == '\'' && !d) q = !q;
            else if (ch == '"' && !q) d = !d;
            else if (ch == ';' && !q && !d) return false;
            else if (ch == '$' && !q && !d) return false; // a dollar-quoted body: let the server read it
        }
        return true;
    }

    private void clearResults() throws SQLException {
        NucleusResultSet was = current;
        current = null;
        if (was != null) was.close();
        for (Object r : results) {
            if (r instanceof NucleusResultSet rs) rs.close();
        }
        results.clear();
        updateCount = -1;
        generated = null;
    }

    /** Makes the next result current. */
    private void advance() {
        current = null;
        updateCount = -1;
        if (results.isEmpty()) return;
        Object r = results.remove(0);
        if (r instanceof NucleusResultSet rs) current = rs;
        else updateCount = (Long) r;
    }

    void completed(NucleusResultSet rs) throws SQLException {
        if (!closed && closeOnCompletion && rs == current) close();
    }

    @Override
    public ResultSet executeQuery(String sql) throws SQLException {
        open();
        run(plain(sql), new Object[0], false);
        return requireRows();
    }

    ResultSet requireRows() throws SQLException {
        if (current == null) {
            throw new SQLException("the statement returned no rows", "02000");
        }
        return current;
    }

    @Override
    public int executeUpdate(String sql) throws SQLException {
        return (int) executeLargeUpdate(sql);
    }

    @Override
    public long executeLargeUpdate(String sql) throws SQLException {
        open();
        run(plain(sql), new Object[0], false);
        return count();
    }

    long count() throws SQLException {
        if (current != null) {
            throw new SQLException("the statement returned rows: use executeQuery", "0100C");
        }
        return Math.max(updateCount, 0);
    }

    @Override
    public boolean execute(String sql) throws SQLException {
        open();
        run(plain(sql), new Object[0], false);
        return current != null;
    }

    // Generated keys: RETURNING, added to an INSERT, UPDATE, DELETE or MERGE.

    static String returning(String sql, String[] columns) {
        String t = sql.strip();
        if (t.endsWith(";")) t = t.substring(0, t.length() - 1).strip();
        String head = t.length() >= 6 ? t.substring(0, 6).toLowerCase(Locale.ROOT) : "";
        if (!(head.equals("insert") || head.equals("update") || head.equals("delete") || head.equals("merge ")) && !t.toLowerCase(Locale.ROOT).startsWith("with")) {
            return null;
        }
        if (t.toLowerCase(Locale.ROOT).matches("(?s).*\\breturning\\b.*")) return t;
        if (columns == null || columns.length == 0) return t + " RETURNING *";
        StringBuilder b = new StringBuilder(t).append(" RETURNING ");
        for (int i = 0; i < columns.length; i++) {
            if (i > 0) b.append(", ");
            String c = columns[i];
            b.append(c.matches("[a-z_][a-z0-9_]*") ? c : '"' + c.replace("\"", "\"\"") + '"');
        }
        return b.toString();
    }

    private boolean runWithKeys(String sql, String[] columns, boolean keys) throws SQLException {
        open();
        String text = plain(sql);
        String withKeys = keys ? returning(text, columns) : null;
        run(withKeys != null ? withKeys : text, new Object[0], withKeys != null);
        return current != null;
    }

    @Override
    public int executeUpdate(String sql, int keys) throws SQLException {
        runWithKeys(sql, null, keys == RETURN_GENERATED_KEYS);
        return (int) count();
    }

    @Override
    public int executeUpdate(String sql, int[] columnIndexes) throws SQLException {
        throw new SQLFeatureNotSupportedException("generated keys by column index: name the columns");
    }

    @Override
    public int executeUpdate(String sql, String[] columnNames) throws SQLException {
        runWithKeys(sql, columnNames, true);
        return (int) count();
    }

    @Override
    public long executeLargeUpdate(String sql, int keys) throws SQLException {
        runWithKeys(sql, null, keys == RETURN_GENERATED_KEYS);
        return count();
    }

    @Override
    public long executeLargeUpdate(String sql, int[] columnIndexes) throws SQLException {
        throw new SQLFeatureNotSupportedException("generated keys by column index: name the columns");
    }

    @Override
    public long executeLargeUpdate(String sql, String[] columnNames) throws SQLException {
        runWithKeys(sql, columnNames, true);
        return count();
    }

    @Override
    public boolean execute(String sql, int keys) throws SQLException {
        return runWithKeys(sql, null, keys == RETURN_GENERATED_KEYS);
    }

    @Override
    public boolean execute(String sql, int[] columnIndexes) throws SQLException {
        throw new SQLFeatureNotSupportedException("generated keys by column index: name the columns");
    }

    @Override
    public boolean execute(String sql, String[] columnNames) throws SQLException {
        return runWithKeys(sql, columnNames, true);
    }

    void setGenerated(ResultSet rs) {
        generated = rs;
    }

    @Override
    public ResultSet getGeneratedKeys() throws SQLException {
        open();
        if (generated == null) {
            return NucleusResultSet.of(this, new String[0][], List.of());
        }
        return generated;
    }

    @Override
    public ResultSet getResultSet() throws SQLException {
        open();
        return current;
    }

    @Override
    public int getUpdateCount() throws SQLException {
        open();
        return current != null ? -1 : (int) updateCount;
    }

    @Override
    public long getLargeUpdateCount() throws SQLException {
        open();
        return current != null ? -1 : updateCount;
    }

    @Override
    public boolean getMoreResults() throws SQLException {
        return getMoreResults(CLOSE_CURRENT_RESULT);
    }

    @Override
    public boolean getMoreResults(int what) throws SQLException {
        open();
        if (current != null && what != KEEP_CURRENT_RESULT) current.close();
        advance();
        return current != null;
    }

    // Batches: the statements pipelined, one round trip.

    @Override
    public void addBatch(String sql) throws SQLException {
        open();
        batch.add(plain(sql));
    }

    @Override
    public void clearBatch() throws SQLException {
        open();
        batch.clear();
    }

    @Override
    public int[] executeBatch() throws SQLException {
        long[] n = executeLargeBatch();
        int[] out = new int[n.length];
        for (int i = 0; i < n.length; i++) out[i] = (int) n[i];
        return out;
    }

    @Override
    public long[] executeLargeBatch() throws SQLException {
        open();
        List<NucleusClient.Statement> statements = new ArrayList<>(batch.size());
        for (String s : batch) statements.add(new NucleusClient.Statement(s));
        batch.clear();
        return connection.batch(statements);
    }

    // Settings.

    @Override
    public void close() throws SQLException {
        if (closed) return;
        clearResults();
        closed = true;
        connection.forget(this);
    }

    @Override public boolean isClosed() { return closed; }
    @Override public int getMaxFieldSize() throws SQLException { open(); return 0; }
    @Override public void setMaxFieldSize(int max) throws SQLException { open(); }
    @Override public int getMaxRows() throws SQLException { open(); return maxRows; }

    @Override
    public void setMaxRows(int max) throws SQLException {
        open();
        if (max < 0) throw new SQLException("a maximum row count is not negative", "22023");
        maxRows = max;
    }

    @Override public long getLargeMaxRows() throws SQLException { return getMaxRows(); }
    @Override public void setLargeMaxRows(long max) throws SQLException { setMaxRows((int) Math.min(max, Integer.MAX_VALUE)); }
    @Override public void setEscapeProcessing(boolean enable) throws SQLException { open(); escapes = enable; }
    @Override public int getQueryTimeout() throws SQLException { open(); return queryTimeout; }

    @Override
    public void setQueryTimeout(int seconds) throws SQLException {
        open();
        if (seconds < 0) throw new SQLException("a timeout is not negative", "22023");
        queryTimeout = seconds;
        connection.statementTimeout(seconds);
    }

    /**
     * Cancels this statement's execution from another thread: it ends with {@code 57014}, and
     * the connection goes on. Nothing when it has ended — what another statement of the
     * connection runs is never stopped. A batch is not cancelled.
     */
    @Override
    public void cancel() throws SQLException {
        open();
        NucleusClient.CancelToken t = running;
        if (t == null) return;
        try {
            t.cancel();
        } catch (NucleusException e) {
            throw NucleusConnection.sqlError(e);
        }
    }

    @Override public SQLWarning getWarnings() throws SQLException { open(); return null; }
    @Override public void clearWarnings() throws SQLException { open(); }

    @Override
    public void setCursorName(String name) throws SQLException {
        throw new SQLFeatureNotSupportedException("named cursors");
    }

    @Override
    public void setFetchDirection(int direction) throws SQLException {
        open();
        if (direction != ResultSet.FETCH_FORWARD) {
            throw new SQLFeatureNotSupportedException("rows are fetched forward");
        }
    }

    @Override public int getFetchDirection() throws SQLException { open(); return ResultSet.FETCH_FORWARD; }

    @Override
    public void setFetchSize(int rows) throws SQLException {
        open();
        if (rows < 0) throw new SQLException("a fetch size is not negative", "22023");
        fetchSize = rows;
    }

    @Override public int getFetchSize() throws SQLException { open(); return fetchSize; }
    @Override public int getResultSetConcurrency() throws SQLException { open(); return ResultSet.CONCUR_READ_ONLY; }
    @Override public int getResultSetType() throws SQLException { open(); return resultType; }
    @Override public int getResultSetHoldability() throws SQLException { open(); return ResultSet.HOLD_CURSORS_OVER_COMMIT; }
    @Override public Connection getConnection() throws SQLException { open(); return connection; }
    @Override public void setPoolable(boolean poolable) throws SQLException { open(); }
    @Override public boolean isPoolable() throws SQLException { open(); return false; }
    @Override public void closeOnCompletion() throws SQLException { open(); closeOnCompletion = true; }
    @Override public boolean isCloseOnCompletion() throws SQLException { open(); return closeOnCompletion; }

    @Override
    public <T> T unwrap(Class<T> iface) throws SQLException {
        if (iface.isInstance(this)) return iface.cast(this);
        throw new SQLException("not a wrapper of " + iface.getName(), "22023");
    }

    @Override
    public boolean isWrapperFor(Class<?> iface) {
        return iface.isInstance(this);
    }
}
