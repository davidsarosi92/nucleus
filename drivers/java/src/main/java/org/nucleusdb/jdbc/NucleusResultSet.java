// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.jdbc;

import java.io.ByteArrayInputStream;
import java.io.InputStream;
import java.io.Reader;
import java.io.StringReader;
import java.math.BigDecimal;
import java.math.RoundingMode;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.sql.Blob;
import java.sql.Clob;
import java.sql.Date;
import java.sql.NClob;
import java.sql.Ref;
import java.sql.ResultSet;
import java.sql.ResultSetMetaData;
import java.sql.RowId;
import java.sql.SQLException;
import java.sql.SQLFeatureNotSupportedException;
import java.sql.SQLWarning;
import java.sql.SQLXML;
import java.sql.Statement;
import java.sql.Time;
import java.sql.Timestamp;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.LocalTime;
import java.time.ZoneId;
import java.util.ArrayList;
import java.util.Calendar;
import java.util.HashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import org.nucleusdb.Column;
import org.nucleusdb.Ext;
import org.nucleusdb.NucleusException;

/**
 * A statement's rows. Rows read whole (the default) can be scrolled; rows streamed (a fetch
 * size, outside auto-commit) are read forward only, and are read whole if the connection runs
 * another statement before they are done. Read only.
 */
public final class NucleusResultSet implements ResultSet {
    private final NucleusStatement statement;
    final List<Column> columns;
    private List<List<Object>> rows;
    /** Rows still to come from the server (streamed), else null. */
    private Iterator<List<Object>> source;
    private AutoCloseable sourceHandle;
    /** The row the result set is on: -1 before the first; {@code rows.size()} after the last. */
    private int at = -1;
    /** The row number (from 0) of {@code rows}' first: after a streamed part, its length. */
    private int base;
    private List<Object> current;
    private boolean wasNull;
    private boolean closed;
    private final int type;
    private int fetchSize;
    private int maxRows;
    private Map<String, Integer> byName;

    NucleusResultSet(NucleusStatement statement, List<Column> columns, List<List<Object>> rows, int type) {
        this.statement = statement;
        this.columns = columns;
        this.rows = rows;
        this.type = type;
    }

    /** Rows streamed from {@code source}, closed with {@code handle}. */
    NucleusResultSet(NucleusStatement statement, List<Column> columns, Iterator<List<Object>> source,
                     AutoCloseable handle, int maxRows) {
        this(statement, columns, new ArrayList<>(), TYPE_FORWARD_ONLY);
        this.source = source;
        this.sourceHandle = handle;
        this.maxRows = maxRows;
    }

    /** A result set of {@code columns} (name and type) and fixed rows: the metadata's. */
    static NucleusResultSet of(NucleusStatement statement, String[][] columns, List<List<Object>> rows) {
        List<Column> cs = new ArrayList<>();
        for (String[] c : columns) cs.add(new Column(c[0], c[1]));
        return new NucleusResultSet(statement, cs, rows, TYPE_SCROLL_INSENSITIVE);
    }

    /** Reads the rest of a streamed result into memory (the connection needs the line). */
    void detach() throws SQLException {
        if (source == null) return;
        base = at + 1;
        try {
            while (source.hasNext() && (maxRows == 0 || base + rows.size() < maxRows)) {
                rows.add(source.next());
            }
        } catch (NucleusException e) {
            throw NucleusConnection.sqlError(e);
        } finally {
            closeSource();
        }
    }

    private void closeSource() {
        if (sourceHandle != null) {
            try {
                sourceHandle.close();
            } catch (Exception ignored) {
                // the cursor's statement has ended either way
            }
        }
        source = null;
        sourceHandle = null;
        if (statement != null) statement.connection().streamDone(this);
    }

    private void open() throws SQLException {
        if (closed) throw new SQLException("the result set is closed", "55000");
    }

    private void scrollable() throws SQLException {
        open();
        if (type == TYPE_FORWARD_ONLY) {
            throw new SQLException("the result set is forward only", "24000");
        }
    }

    private Object value(int i) throws SQLException {
        open();
        if (current == null) throw new SQLException("the result set is not on a row", "24000");
        if (i < 1 || i > columns.size()) {
            throw new SQLException("column index " + i + " is out of range 1.." + columns.size(), "22023");
        }
        Object v = current.get(i - 1);
        wasNull = v == null;
        return v;
    }

    private String typeOf(int i) {
        return columns.get(i - 1).type();
    }

    @Override
    public boolean next() throws SQLException {
        open();
        if (source != null) {
            // Streamed: the rows held are dropped as they are passed.
            try {
                if ((maxRows == 0 || at + 1 < maxRows) && source.hasNext()) {
                    current = source.next();
                    at++;
                    return true;
                }
            } catch (NucleusException e) {
                throw NucleusConnection.sqlError(e);
            }
            closeSource();
            current = null;
            at++;
            return false;
        }
        // Rows read whole after streaming ones (detach) start at base.
        int next = at + 1 - base;
        if (next < rows.size()) {
            at++;
            current = rows.get(next);
            return true;
        }
        at = base + rows.size();
        current = null;
        return false;
    }

    @Override
    public void close() throws SQLException {
        if (closed) return;
        closed = true;
        if (source != null) closeSource();
        rows = List.of();
        current = null;
        if (statement != null) statement.completed(this);
    }

    @Override
    public boolean wasNull() throws SQLException {
        return wasNull;
    }

    @Override
    public String getString(int i) throws SQLException {
        return Values.text(value(i));
    }

    @Override
    public boolean getBoolean(int i) throws SQLException {
        Object v = value(i);
        return v != null && convert(() -> Values.toBoolean(v), i, "boolean");
    }

    @Override
    public byte getByte(int i) throws SQLException {
        return (byte) getLong(i);
    }

    @Override
    public short getShort(int i) throws SQLException {
        return (short) getLong(i);
    }

    @Override
    public int getInt(int i) throws SQLException {
        long v = getLong(i);
        if (v != (int) v) throw new SQLException("value " + v + " is out of range for an int", "22003");
        return (int) v;
    }

    @Override
    public long getLong(int i) throws SQLException {
        Object v = value(i);
        return v == null ? 0 : convert(() -> Values.toLong(v), i, "long");
    }

    @Override
    public float getFloat(int i) throws SQLException {
        return (float) getDouble(i);
    }

    @Override
    public double getDouble(int i) throws SQLException {
        Object v = value(i);
        return v == null ? 0 : convert(() -> Values.toDouble(v), i, "double");
    }

    @Override
    @Deprecated
    public BigDecimal getBigDecimal(int i, int scale) throws SQLException {
        BigDecimal d = getBigDecimal(i);
        return d == null ? null : d.setScale(scale, RoundingMode.HALF_UP);
    }

    @Override
    public BigDecimal getBigDecimal(int i) throws SQLException {
        Object v = value(i);
        return v == null ? null : convert(() -> Values.toBigDecimal(v), i, "BigDecimal");
    }

    @Override
    public byte[] getBytes(int i) throws SQLException {
        Object v = value(i);
        if (v == null) return null;
        if (v instanceof byte[] b) return b;
        if (v instanceof Ext e) return e.data();
        return Values.text(v).getBytes(StandardCharsets.UTF_8);
    }

    @Override
    public Date getDate(int i) throws SQLException {
        Object v = value(i);
        return v == null ? null : Date.valueOf(convert(() -> Values.toLocalDate(v), i, "date"));
    }

    @Override
    public Time getTime(int i) throws SQLException {
        Object v = value(i);
        return v == null ? null : Time.valueOf(convert(() -> Values.toLocalTime(v), i, "time"));
    }

    @Override
    public Timestamp getTimestamp(int i) throws SQLException {
        Object v = value(i);
        return v == null ? null : Timestamp.from(convert(() -> Values.toInstant(v), i, "timestamp"));
    }

    @Override
    public Date getDate(int i, Calendar cal) throws SQLException {
        Object v = value(i);
        if (v == null) return null;
        if (cal == null || v instanceof java.time.OffsetDateTime) return getDate(i);
        LocalDate d = Values.toLocalDate(v);
        return new Date(d.atStartOfDay(cal.getTimeZone().toZoneId()).toInstant().toEpochMilli());
    }

    @Override
    public Time getTime(int i, Calendar cal) throws SQLException {
        Object v = value(i);
        if (v == null) return null;
        if (cal == null) return getTime(i);
        LocalTime t = Values.toLocalTime(v);
        return new Time(t.atDate(LocalDate.of(1970, 1, 1)).atZone(cal.getTimeZone().toZoneId()).toInstant().toEpochMilli());
    }

    @Override
    public Timestamp getTimestamp(int i, Calendar cal) throws SQLException {
        Object v = value(i);
        if (v == null) return null;
        // A timestamp without a zone is read in the calendar's; an instant is one.
        if (cal == null || !(v instanceof LocalDateTime t)) return getTimestamp(i);
        ZoneId zone = cal.getTimeZone().toZoneId();
        return Timestamp.from(t.atZone(zone).toInstant());
    }

    @Override
    public InputStream getAsciiStream(int i) throws SQLException {
        String s = getString(i);
        return s == null ? null : new ByteArrayInputStream(s.getBytes(StandardCharsets.US_ASCII));
    }

    @Override
    @Deprecated
    public InputStream getUnicodeStream(int i) throws SQLException {
        String s = getString(i);
        return s == null ? null : new ByteArrayInputStream(s.getBytes(StandardCharsets.UTF_16BE));
    }

    @Override
    public InputStream getBinaryStream(int i) throws SQLException {
        byte[] b = getBytes(i);
        return b == null ? null : new ByteArrayInputStream(b);
    }

    @Override
    public Reader getCharacterStream(int i) throws SQLException {
        String s = getString(i);
        return s == null ? null : new StringReader(s);
    }

    @Override
    public Object getObject(int i) throws SQLException {
        return Values.object(value(i), typeOf(i));
    }

    @Override
    public <T> T getObject(int i, Class<T> type) throws SQLException {
        if (type == null) throw new SQLException("no class given", "22023");
        return Values.as(value(i), type, typeOf(i));
    }

    @Override
    public Object getObject(int i, Map<String, Class<?>> map) throws SQLException {
        return getObject(i);
    }

    @Override
    public java.sql.Array getArray(int i) throws SQLException {
        Object v = value(i);
        if (v == null) return null;
        if (v instanceof List<?> l) return new NucleusArray(typeOf(i), l);
        throw new SQLException("column " + i + " is not an array", "22023");
    }

    @Override
    public Blob getBlob(int i) throws SQLException {
        byte[] b = getBytes(i);
        return b == null ? null : new javax.sql.rowset.serial.SerialBlob(b);
    }

    @Override
    public Clob getClob(int i) throws SQLException {
        String s = getString(i);
        return s == null ? null : new javax.sql.rowset.serial.SerialClob(s.toCharArray());
    }

    @Override
    public NClob getNClob(int i) throws SQLException {
        throw new SQLFeatureNotSupportedException("NClob");
    }

    @Override
    public URL getURL(int i) throws SQLException {
        String s = getString(i);
        try {
            return s == null ? null : new java.net.URI(s).toURL();
        } catch (Exception e) {
            throw new SQLException("not a URL: " + s, "22023", e);
        }
    }

    @Override
    public String getNString(int i) throws SQLException {
        return getString(i);
    }

    @Override
    public Reader getNCharacterStream(int i) throws SQLException {
        return getCharacterStream(i);
    }

    @Override
    public Ref getRef(int i) throws SQLException {
        throw new SQLFeatureNotSupportedException("Ref");
    }

    @Override
    public RowId getRowId(int i) throws SQLException {
        throw new SQLFeatureNotSupportedException("RowId");
    }

    @Override
    public SQLXML getSQLXML(int i) throws SQLException {
        throw new SQLFeatureNotSupportedException("SQLXML");
    }

    private interface Conversion<T> {
        T get();
    }

    private <T> T convert(Conversion<T> c, int i, String to) throws SQLException {
        try {
            return c.get();
        } catch (RuntimeException e) {
            throw new SQLException("cannot read column " + columns.get(i - 1).name() + " (" + typeOf(i)
                    + ") as " + to + ": " + e.getMessage(), "22023", e);
        }
    }

    // By name: the first column of the name, case not minding unless quoted-exact.

    @Override
    public int findColumn(String label) throws SQLException {
        open();
        if (byName == null) {
            byName = new HashMap<>();
            for (int i = columns.size(); i >= 1; i--) {
                byName.put(columns.get(i - 1).name(), i);
            }
            for (int i = columns.size(); i >= 1; i--) {
                byName.putIfAbsent(columns.get(i - 1).name().toLowerCase(Locale.ROOT), i);
            }
        }
        Integer i = byName.get(label);
        if (i == null) i = byName.get(label.toLowerCase(Locale.ROOT));
        if (i == null) throw new SQLException("the result has no column \"" + label + "\"", "42703");
        return i;
    }

    @Override public String getString(String c) throws SQLException { return getString(findColumn(c)); }
    @Override public boolean getBoolean(String c) throws SQLException { return getBoolean(findColumn(c)); }
    @Override public byte getByte(String c) throws SQLException { return getByte(findColumn(c)); }
    @Override public short getShort(String c) throws SQLException { return getShort(findColumn(c)); }
    @Override public int getInt(String c) throws SQLException { return getInt(findColumn(c)); }
    @Override public long getLong(String c) throws SQLException { return getLong(findColumn(c)); }
    @Override public float getFloat(String c) throws SQLException { return getFloat(findColumn(c)); }
    @Override public double getDouble(String c) throws SQLException { return getDouble(findColumn(c)); }
    @Override @Deprecated public BigDecimal getBigDecimal(String c, int scale) throws SQLException { return getBigDecimal(findColumn(c), scale); }
    @Override public byte[] getBytes(String c) throws SQLException { return getBytes(findColumn(c)); }
    @Override public Date getDate(String c) throws SQLException { return getDate(findColumn(c)); }
    @Override public Time getTime(String c) throws SQLException { return getTime(findColumn(c)); }
    @Override public Timestamp getTimestamp(String c) throws SQLException { return getTimestamp(findColumn(c)); }
    @Override public InputStream getAsciiStream(String c) throws SQLException { return getAsciiStream(findColumn(c)); }
    @Override @Deprecated public InputStream getUnicodeStream(String c) throws SQLException { return getUnicodeStream(findColumn(c)); }
    @Override public InputStream getBinaryStream(String c) throws SQLException { return getBinaryStream(findColumn(c)); }
    @Override public Object getObject(String c) throws SQLException { return getObject(findColumn(c)); }
    @Override public Reader getCharacterStream(String c) throws SQLException { return getCharacterStream(findColumn(c)); }
    @Override public BigDecimal getBigDecimal(String c) throws SQLException { return getBigDecimal(findColumn(c)); }
    @Override public Object getObject(String c, Map<String, Class<?>> map) throws SQLException { return getObject(findColumn(c), map); }
    @Override public Ref getRef(String c) throws SQLException { return getRef(findColumn(c)); }
    @Override public Blob getBlob(String c) throws SQLException { return getBlob(findColumn(c)); }
    @Override public Clob getClob(String c) throws SQLException { return getClob(findColumn(c)); }
    @Override public java.sql.Array getArray(String c) throws SQLException { return getArray(findColumn(c)); }
    @Override public Date getDate(String c, Calendar cal) throws SQLException { return getDate(findColumn(c), cal); }
    @Override public Time getTime(String c, Calendar cal) throws SQLException { return getTime(findColumn(c), cal); }
    @Override public Timestamp getTimestamp(String c, Calendar cal) throws SQLException { return getTimestamp(findColumn(c), cal); }
    @Override public URL getURL(String c) throws SQLException { return getURL(findColumn(c)); }
    @Override public RowId getRowId(String c) throws SQLException { return getRowId(findColumn(c)); }
    @Override public NClob getNClob(String c) throws SQLException { return getNClob(findColumn(c)); }
    @Override public SQLXML getSQLXML(String c) throws SQLException { return getSQLXML(findColumn(c)); }
    @Override public String getNString(String c) throws SQLException { return getNString(findColumn(c)); }
    @Override public Reader getNCharacterStream(String c) throws SQLException { return getNCharacterStream(findColumn(c)); }
    @Override public <T> T getObject(String c, Class<T> type) throws SQLException { return getObject(findColumn(c), type); }

    @Override
    public SQLWarning getWarnings() throws SQLException {
        open();
        return null;
    }

    @Override
    public void clearWarnings() throws SQLException {
        open();
    }

    @Override
    public String getCursorName() throws SQLException {
        throw new SQLFeatureNotSupportedException("named cursors");
    }

    @Override
    public ResultSetMetaData getMetaData() throws SQLException {
        open();
        return new NucleusResultSetMetaData(columns);
    }

    // Position.

    @Override
    public boolean isBeforeFirst() throws SQLException {
        open();
        return at < 0 && (source != null || !rows.isEmpty());
    }

    @Override
    public boolean isAfterLast() throws SQLException {
        open();
        return source == null && current == null && at >= 0 && !rows.isEmpty();
    }

    @Override
    public boolean isFirst() throws SQLException {
        open();
        return at == 0 && current != null;
    }

    @Override
    public boolean isLast() throws SQLException {
        open();
        if (current == null) return false;
        if (source != null) {
            try {
                return !source.hasNext();
            } catch (NucleusException e) {
                throw NucleusConnection.sqlError(e);
            }
        }
        return at == rows.size() - 1;
    }

    @Override
    public void beforeFirst() throws SQLException {
        scrollable();
        at = -1;
        current = null;
    }

    @Override
    public void afterLast() throws SQLException {
        scrollable();
        at = rows.size();
        current = null;
    }

    @Override
    public boolean first() throws SQLException {
        return absolute(1);
    }

    @Override
    public boolean last() throws SQLException {
        return absolute(-1);
    }

    @Override
    public int getRow() throws SQLException {
        open();
        return current == null ? 0 : at + 1;
    }

    @Override
    public boolean absolute(int row) throws SQLException {
        scrollable();
        int n = rows.size();
        int target = row > 0 ? row - 1 : n + row;
        if (target < 0) {
            at = -1;
            current = null;
            return false;
        }
        if (target >= n) {
            at = n;
            current = null;
            return false;
        }
        at = target;
        current = rows.get(at);
        return true;
    }

    @Override
    public boolean relative(int by) throws SQLException {
        scrollable();
        int target = at + by;
        return absolute(target < 0 ? 0 : target + 1) && current != null;
    }

    @Override
    public boolean previous() throws SQLException {
        scrollable();
        if (at <= 0) {
            at = -1;
            current = null;
            return false;
        }
        at--;
        current = rows.get(at);
        return true;
    }

    @Override
    public void setFetchDirection(int direction) throws SQLException {
        open();
        if (direction != FETCH_FORWARD) scrollable();
    }

    @Override
    public int getFetchDirection() throws SQLException {
        return FETCH_FORWARD;
    }

    @Override
    public void setFetchSize(int rows) throws SQLException {
        if (rows < 0) throw new SQLException("a fetch size is not negative", "22023");
        fetchSize = rows;
    }

    @Override
    public int getFetchSize() throws SQLException {
        return fetchSize;
    }

    @Override
    public int getType() throws SQLException {
        return type;
    }

    @Override
    public int getConcurrency() throws SQLException {
        return CONCUR_READ_ONLY;
    }

    @Override
    public int getHoldability() throws SQLException {
        return HOLD_CURSORS_OVER_COMMIT;
    }

    @Override
    public boolean isClosed() throws SQLException {
        return closed;
    }

    @Override
    public Statement getStatement() throws SQLException {
        return statement;
    }

    // Updates through a result set: not supported (read only).

    private static SQLException readOnly() {
        return new SQLFeatureNotSupportedException("the result set is read only");
    }

    @Override public boolean rowUpdated() throws SQLException { return false; }
    @Override public boolean rowInserted() throws SQLException { return false; }
    @Override public boolean rowDeleted() throws SQLException { return false; }
    @Override public void updateNull(int i) throws SQLException { throw readOnly(); }
    @Override public void updateBoolean(int i, boolean x) throws SQLException { throw readOnly(); }
    @Override public void updateByte(int i, byte x) throws SQLException { throw readOnly(); }
    @Override public void updateShort(int i, short x) throws SQLException { throw readOnly(); }
    @Override public void updateInt(int i, int x) throws SQLException { throw readOnly(); }
    @Override public void updateLong(int i, long x) throws SQLException { throw readOnly(); }
    @Override public void updateFloat(int i, float x) throws SQLException { throw readOnly(); }
    @Override public void updateDouble(int i, double x) throws SQLException { throw readOnly(); }
    @Override public void updateBigDecimal(int i, BigDecimal x) throws SQLException { throw readOnly(); }
    @Override public void updateString(int i, String x) throws SQLException { throw readOnly(); }
    @Override public void updateBytes(int i, byte[] x) throws SQLException { throw readOnly(); }
    @Override public void updateDate(int i, Date x) throws SQLException { throw readOnly(); }
    @Override public void updateTime(int i, Time x) throws SQLException { throw readOnly(); }
    @Override public void updateTimestamp(int i, Timestamp x) throws SQLException { throw readOnly(); }
    @Override public void updateAsciiStream(int i, InputStream x, int length) throws SQLException { throw readOnly(); }
    @Override public void updateBinaryStream(int i, InputStream x, int length) throws SQLException { throw readOnly(); }
    @Override public void updateCharacterStream(int i, Reader x, int length) throws SQLException { throw readOnly(); }
    @Override public void updateObject(int i, Object x, int scale) throws SQLException { throw readOnly(); }
    @Override public void updateObject(int i, Object x) throws SQLException { throw readOnly(); }
    @Override public void updateNull(String c) throws SQLException { throw readOnly(); }
    @Override public void updateBoolean(String c, boolean x) throws SQLException { throw readOnly(); }
    @Override public void updateByte(String c, byte x) throws SQLException { throw readOnly(); }
    @Override public void updateShort(String c, short x) throws SQLException { throw readOnly(); }
    @Override public void updateInt(String c, int x) throws SQLException { throw readOnly(); }
    @Override public void updateLong(String c, long x) throws SQLException { throw readOnly(); }
    @Override public void updateFloat(String c, float x) throws SQLException { throw readOnly(); }
    @Override public void updateDouble(String c, double x) throws SQLException { throw readOnly(); }
    @Override public void updateBigDecimal(String c, BigDecimal x) throws SQLException { throw readOnly(); }
    @Override public void updateString(String c, String x) throws SQLException { throw readOnly(); }
    @Override public void updateBytes(String c, byte[] x) throws SQLException { throw readOnly(); }
    @Override public void updateDate(String c, Date x) throws SQLException { throw readOnly(); }
    @Override public void updateTime(String c, Time x) throws SQLException { throw readOnly(); }
    @Override public void updateTimestamp(String c, Timestamp x) throws SQLException { throw readOnly(); }
    @Override public void updateAsciiStream(String c, InputStream x, int length) throws SQLException { throw readOnly(); }
    @Override public void updateBinaryStream(String c, InputStream x, int length) throws SQLException { throw readOnly(); }
    @Override public void updateCharacterStream(String c, Reader x, int length) throws SQLException { throw readOnly(); }
    @Override public void updateObject(String c, Object x, int scale) throws SQLException { throw readOnly(); }
    @Override public void updateObject(String c, Object x) throws SQLException { throw readOnly(); }
    @Override public void insertRow() throws SQLException { throw readOnly(); }
    @Override public void updateRow() throws SQLException { throw readOnly(); }
    @Override public void deleteRow() throws SQLException { throw readOnly(); }
    @Override public void refreshRow() throws SQLException { throw readOnly(); }
    @Override public void cancelRowUpdates() throws SQLException { throw readOnly(); }
    @Override public void moveToInsertRow() throws SQLException { throw readOnly(); }
    @Override public void moveToCurrentRow() throws SQLException { throw readOnly(); }
    @Override public void updateRef(int i, Ref x) throws SQLException { throw readOnly(); }
    @Override public void updateRef(String c, Ref x) throws SQLException { throw readOnly(); }
    @Override public void updateBlob(int i, Blob x) throws SQLException { throw readOnly(); }
    @Override public void updateBlob(String c, Blob x) throws SQLException { throw readOnly(); }
    @Override public void updateClob(int i, Clob x) throws SQLException { throw readOnly(); }
    @Override public void updateClob(String c, Clob x) throws SQLException { throw readOnly(); }
    @Override public void updateArray(int i, java.sql.Array x) throws SQLException { throw readOnly(); }
    @Override public void updateArray(String c, java.sql.Array x) throws SQLException { throw readOnly(); }
    @Override public void updateRowId(int i, RowId x) throws SQLException { throw readOnly(); }
    @Override public void updateRowId(String c, RowId x) throws SQLException { throw readOnly(); }
    @Override public void updateNString(int i, String x) throws SQLException { throw readOnly(); }
    @Override public void updateNString(String c, String x) throws SQLException { throw readOnly(); }
    @Override public void updateNClob(int i, NClob x) throws SQLException { throw readOnly(); }
    @Override public void updateNClob(String c, NClob x) throws SQLException { throw readOnly(); }
    @Override public void updateSQLXML(int i, SQLXML x) throws SQLException { throw readOnly(); }
    @Override public void updateSQLXML(String c, SQLXML x) throws SQLException { throw readOnly(); }
    @Override public void updateNCharacterStream(int i, Reader x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateNCharacterStream(String c, Reader x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateAsciiStream(int i, InputStream x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateBinaryStream(int i, InputStream x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateCharacterStream(int i, Reader x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateAsciiStream(String c, InputStream x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateBinaryStream(String c, InputStream x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateCharacterStream(String c, Reader x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateBlob(int i, InputStream x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateBlob(String c, InputStream x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateClob(int i, Reader x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateClob(String c, Reader x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateNClob(int i, Reader x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateNClob(String c, Reader x, long length) throws SQLException { throw readOnly(); }
    @Override public void updateNCharacterStream(int i, Reader x) throws SQLException { throw readOnly(); }
    @Override public void updateNCharacterStream(String c, Reader x) throws SQLException { throw readOnly(); }
    @Override public void updateAsciiStream(int i, InputStream x) throws SQLException { throw readOnly(); }
    @Override public void updateBinaryStream(int i, InputStream x) throws SQLException { throw readOnly(); }
    @Override public void updateCharacterStream(int i, Reader x) throws SQLException { throw readOnly(); }
    @Override public void updateAsciiStream(String c, InputStream x) throws SQLException { throw readOnly(); }
    @Override public void updateBinaryStream(String c, InputStream x) throws SQLException { throw readOnly(); }
    @Override public void updateCharacterStream(String c, Reader x) throws SQLException { throw readOnly(); }
    @Override public void updateBlob(int i, InputStream x) throws SQLException { throw readOnly(); }
    @Override public void updateBlob(String c, InputStream x) throws SQLException { throw readOnly(); }
    @Override public void updateClob(int i, Reader x) throws SQLException { throw readOnly(); }
    @Override public void updateClob(String c, Reader x) throws SQLException { throw readOnly(); }
    @Override public void updateNClob(int i, Reader x) throws SQLException { throw readOnly(); }
    @Override public void updateNClob(String c, Reader x) throws SQLException { throw readOnly(); }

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
