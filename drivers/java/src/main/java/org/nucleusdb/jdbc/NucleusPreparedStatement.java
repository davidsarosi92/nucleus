// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.jdbc;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.Reader;
import java.math.BigDecimal;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.sql.Blob;
import java.sql.Clob;
import java.sql.Date;
import java.sql.NClob;
import java.sql.ParameterMetaData;
import java.sql.PreparedStatement;
import java.sql.Ref;
import java.sql.ResultSet;
import java.sql.ResultSetMetaData;
import java.sql.RowId;
import java.sql.SQLException;
import java.sql.SQLFeatureNotSupportedException;
import java.sql.SQLType;
import java.sql.SQLXML;
import java.sql.Time;
import java.sql.Timestamp;
import java.sql.Types;
import java.time.LocalDateTime;
import java.time.ZoneId;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Calendar;
import java.util.List;
import org.nucleusdb.NucleusClient;

/**
 * A statement with {@code ?} parameters: they travel apart from the text, typed (nucleus's
 * {@code $1}, {@code $2}, …). Batches are pipelined: one round trip for all.
 */
public final class NucleusPreparedStatement extends NucleusStatement implements PreparedStatement {
    private final String text;
    private final int count;
    /** With RETURNING added for generated keys, else null. */
    private final String keysText;
    private Object[] params;
    private boolean[] set;
    private final List<Object[]> batch = new ArrayList<>();
    private ResultSetMetaData lastMeta;

    NucleusPreparedStatement(NucleusConnection connection, String sql, int resultType, String[] keyColumns, boolean keys)
            throws SQLException {
        super(connection, resultType);
        Sql s = Sql.parse(sql, true);
        this.text = s.text;
        this.count = s.params;
        this.keysText = keys ? returning(s.text, keyColumns) : null;
        this.params = new Object[count];
        this.set = new boolean[count];
    }

    private void bind(int i, Object v) throws SQLException {
        open();
        if (i < 1 || i > count) {
            throw new SQLException("parameter index " + i + " is out of range 1.." + count, "22023");
        }
        params[i - 1] = v;
        set[i - 1] = true;
    }

    private Object[] bound() throws SQLException {
        for (int i = 0; i < count; i++) {
            if (!set[i]) throw new SQLException("no value given for parameter " + (i + 1), "07002");
        }
        return params.clone();
    }

    private void runBound() throws SQLException {
        open();
        run(keysText != null ? keysText : text, bound(), keysText != null);
    }

    @Override
    public ResultSet executeQuery() throws SQLException {
        runBound();
        ResultSet rs = requireRows();
        lastMeta = rs.getMetaData();
        return rs;
    }

    @Override
    public int executeUpdate() throws SQLException {
        return (int) executeLargeUpdate();
    }

    @Override
    public long executeLargeUpdate() throws SQLException {
        runBound();
        return count();
    }

    @Override
    public boolean execute() throws SQLException {
        runBound();
        ResultSet rs = getResultSet();
        if (rs != null) lastMeta = rs.getMetaData();
        return rs != null;
    }

    @Override
    public void addBatch() throws SQLException {
        open();
        batch.add(bound());
    }

    @Override
    public void clearBatch() throws SQLException {
        super.clearBatch();
        batch.clear();
    }

    @Override
    public long[] executeLargeBatch() throws SQLException {
        open();
        List<NucleusClient.Statement> statements = new ArrayList<>(batch.size());
        for (Object[] p : batch) statements.add(new NucleusClient.Statement(keysText != null ? keysText : text, p));
        batch.clear();
        if (keysText == null) return connection.batch(statements);
        // The keys of every row: one result of them all.
        List<List<Object>> keys = new ArrayList<>();
        List<org.nucleusdb.Column> columns = new ArrayList<>();
        long[] counts = connection.batch(statements, keys, columns);
        setGenerated(new NucleusResultSet(this, columns, keys, ResultSet.TYPE_SCROLL_INSENSITIVE));
        return counts;
    }

    @Override
    public int[] executeBatch() throws SQLException {
        long[] n = executeLargeBatch();
        int[] out = new int[n.length];
        for (int i = 0; i < n.length; i++) out[i] = (int) n[i];
        return out;
    }

    @Override
    public void clearParameters() throws SQLException {
        open();
        Arrays.fill(params, null);
        Arrays.fill(set, false);
    }

    @Override
    public ResultSetMetaData getMetaData() throws SQLException {
        open();
        // Known once it has run (nucleus describes a result as it sends it).
        return lastMeta;
    }

    @Override
    public ParameterMetaData getParameterMetaData() throws SQLException {
        open();
        return new Parameters(count);
    }

    // Setters.

    @Override public void setNull(int i, int sqlType) throws SQLException { bind(i, null); }
    @Override public void setNull(int i, int sqlType, String typeName) throws SQLException { bind(i, null); }
    @Override public void setBoolean(int i, boolean x) throws SQLException { bind(i, x); }
    @Override public void setByte(int i, byte x) throws SQLException { bind(i, (short) x); }
    @Override public void setShort(int i, short x) throws SQLException { bind(i, x); }
    @Override public void setInt(int i, int x) throws SQLException { bind(i, x); }
    @Override public void setLong(int i, long x) throws SQLException { bind(i, x); }
    @Override public void setFloat(int i, float x) throws SQLException { bind(i, x); }
    @Override public void setDouble(int i, double x) throws SQLException { bind(i, x); }
    @Override public void setBigDecimal(int i, BigDecimal x) throws SQLException { bind(i, x); }
    @Override public void setString(int i, String x) throws SQLException { bind(i, x); }
    @Override public void setNString(int i, String x) throws SQLException { bind(i, x); }
    @Override public void setBytes(int i, byte[] x) throws SQLException { bind(i, x); }
    @Override public void setDate(int i, Date x) throws SQLException { bind(i, x == null ? null : x.toLocalDate()); }
    @Override public void setTime(int i, Time x) throws SQLException { bind(i, x == null ? null : x.toLocalTime()); }
    @Override public void setTimestamp(int i, Timestamp x) throws SQLException { bind(i, Values.param(x)); }

    @Override
    public void setDate(int i, Date x, Calendar cal) throws SQLException {
        if (x == null || cal == null) {
            setDate(i, x);
            return;
        }
        bind(i, x.toInstant().atZone(cal.getTimeZone().toZoneId()).toLocalDate());
    }

    @Override
    public void setTime(int i, Time x, Calendar cal) throws SQLException {
        if (x == null || cal == null) {
            setTime(i, x);
            return;
        }
        bind(i, LocalDateTime.ofInstant(java.time.Instant.ofEpochMilli(x.getTime()), cal.getTimeZone().toZoneId()).toLocalTime());
    }

    @Override
    public void setTimestamp(int i, Timestamp x, Calendar cal) throws SQLException {
        if (x == null || cal == null) {
            setTimestamp(i, x);
            return;
        }
        // As text with the calendar's offset, as pgjdbc sends it: a timestamptz
        // takes the instant, a timestamp the calendar's wall clock.
        ZoneId zone = cal.getTimeZone().toZoneId();
        bind(i, Values.stamped(x.toInstant(), zone));
    }

    @Override
    public void setObject(int i, Object x) throws SQLException {
        bind(i, Values.param(x));
    }

    @Override
    public void setObject(int i, Object x, int targetSqlType) throws SQLException {
        bind(i, Values.param(Values.param(x), targetSqlType));
    }

    @Override
    public void setObject(int i, Object x, int targetSqlType, int scale) throws SQLException {
        Object v = Values.param(Values.param(x), targetSqlType);
        if (v instanceof BigDecimal d && (targetSqlType == Types.NUMERIC || targetSqlType == Types.DECIMAL)) {
            v = d.setScale(scale, java.math.RoundingMode.HALF_UP);
        }
        bind(i, v);
    }

    @Override
    public void setObject(int i, Object x, SQLType targetSqlType) throws SQLException {
        Integer n = targetSqlType == null ? null : targetSqlType.getVendorTypeNumber();
        if (n == null) setObject(i, x);
        else setObject(i, x, n);
    }

    @Override
    public void setObject(int i, Object x, SQLType targetSqlType, int scale) throws SQLException {
        Integer n = targetSqlType == null ? null : targetSqlType.getVendorTypeNumber();
        if (n == null) setObject(i, x);
        else setObject(i, x, n, scale);
    }

    @Override
    public void setArray(int i, java.sql.Array x) throws SQLException {
        bind(i, x == null ? null : Values.param(x));
    }

    @Override
    public void setURL(int i, URL x) throws SQLException {
        bind(i, x == null ? null : x.toString());
    }

    private static byte[] read(InputStream in, long length) throws SQLException {
        if (in == null) return null;
        try {
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            byte[] buf = new byte[8192];
            long left = length < 0 ? Long.MAX_VALUE : length;
            int n;
            while (left > 0 && (n = in.read(buf, 0, (int) Math.min(buf.length, left))) > 0) {
                out.write(buf, 0, n);
                left -= n;
            }
            return out.toByteArray();
        } catch (IOException e) {
            throw new SQLException("reading the parameter's stream failed", "58030", e);
        }
    }

    private static String read(Reader in, long length) throws SQLException {
        if (in == null) return null;
        try {
            StringBuilder out = new StringBuilder();
            char[] buf = new char[8192];
            long left = length < 0 ? Long.MAX_VALUE : length;
            int n;
            while (left > 0 && (n = in.read(buf, 0, (int) Math.min(buf.length, left))) > 0) {
                out.append(buf, 0, n);
                left -= n;
            }
            return out.toString();
        } catch (IOException e) {
            throw new SQLException("reading the parameter's reader failed", "58030", e);
        }
    }

    @Override public void setAsciiStream(int i, InputStream x, int length) throws SQLException { setAsciiStream(i, x, (long) length); }
    @Override public void setAsciiStream(int i, InputStream x, long length) throws SQLException {
        byte[] b = read(x, length);
        bind(i, b == null ? null : new String(b, StandardCharsets.US_ASCII));
    }
    @Override public void setAsciiStream(int i, InputStream x) throws SQLException { setAsciiStream(i, x, -1L); }
    @Override @Deprecated public void setUnicodeStream(int i, InputStream x, int length) throws SQLException {
        byte[] b = read(x, length);
        bind(i, b == null ? null : new String(b, StandardCharsets.UTF_16BE));
    }
    @Override public void setBinaryStream(int i, InputStream x, int length) throws SQLException { bind(i, read(x, length)); }
    @Override public void setBinaryStream(int i, InputStream x, long length) throws SQLException { bind(i, read(x, length)); }
    @Override public void setBinaryStream(int i, InputStream x) throws SQLException { bind(i, read(x, -1)); }
    @Override public void setCharacterStream(int i, Reader x, int length) throws SQLException { bind(i, read(x, length)); }
    @Override public void setCharacterStream(int i, Reader x, long length) throws SQLException { bind(i, read(x, length)); }
    @Override public void setCharacterStream(int i, Reader x) throws SQLException { bind(i, read(x, -1)); }
    @Override public void setNCharacterStream(int i, Reader x, long length) throws SQLException { bind(i, read(x, length)); }
    @Override public void setNCharacterStream(int i, Reader x) throws SQLException { bind(i, read(x, -1)); }
    @Override public void setBlob(int i, Blob x) throws SQLException { bind(i, x == null ? null : x.getBytes(1, (int) x.length())); }
    @Override public void setBlob(int i, InputStream x, long length) throws SQLException { bind(i, read(x, length)); }
    @Override public void setBlob(int i, InputStream x) throws SQLException { bind(i, read(x, -1)); }
    @Override public void setClob(int i, Clob x) throws SQLException { bind(i, x == null ? null : x.getSubString(1, (int) x.length())); }
    @Override public void setClob(int i, Reader x, long length) throws SQLException { bind(i, read(x, length)); }
    @Override public void setClob(int i, Reader x) throws SQLException { bind(i, read(x, -1)); }
    @Override public void setNClob(int i, NClob x) throws SQLException { setClob(i, x); }
    @Override public void setNClob(int i, Reader x, long length) throws SQLException { bind(i, read(x, length)); }
    @Override public void setNClob(int i, Reader x) throws SQLException { bind(i, read(x, -1)); }

    @Override
    public void setRef(int i, Ref x) throws SQLException {
        throw new SQLFeatureNotSupportedException("Ref");
    }

    @Override
    public void setRowId(int i, RowId x) throws SQLException {
        throw new SQLFeatureNotSupportedException("RowId");
    }

    @Override
    public void setSQLXML(int i, SQLXML x) throws SQLException {
        throw new SQLFeatureNotSupportedException("SQLXML");
    }

    // A text with parameters is not run through the Statement methods.

    private static SQLException notHere() {
        return new SQLException("a PreparedStatement runs its own text: call execute() without SQL", "42000");
    }

    @Override public ResultSet executeQuery(String sql) throws SQLException { throw notHere(); }
    @Override public int executeUpdate(String sql) throws SQLException { throw notHere(); }
    @Override public boolean execute(String sql) throws SQLException { throw notHere(); }
    @Override public void addBatch(String sql) throws SQLException { throw notHere(); }

    /** The parameters: how many (their types are the server's to infer). */
    private record Parameters(int count) implements ParameterMetaData {
        @Override public int getParameterCount() { return count; }
        @Override public int isNullable(int param) { return parameterNullableUnknown; }
        @Override public boolean isSigned(int param) { return false; }
        @Override public int getPrecision(int param) { return 0; }
        @Override public int getScale(int param) { return 0; }
        @Override public int getParameterType(int param) { return Types.OTHER; }
        @Override public String getParameterTypeName(int param) { return "unknown"; }
        @Override public String getParameterClassName(int param) { return "java.lang.Object"; }
        @Override public int getParameterMode(int param) { return parameterModeIn; }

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
}
