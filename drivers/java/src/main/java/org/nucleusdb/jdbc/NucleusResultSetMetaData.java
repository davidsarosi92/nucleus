// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.jdbc;

import java.sql.ResultSetMetaData;
import java.sql.SQLException;
import java.sql.Types;
import java.util.List;
import org.nucleusdb.Column;

/** A result's columns: their names and types (nullability and sizes are not known). */
final class NucleusResultSetMetaData implements ResultSetMetaData {
    private final List<Column> columns;

    NucleusResultSetMetaData(List<Column> columns) {
        this.columns = columns;
    }

    private Column column(int i) throws SQLException {
        if (i < 1 || i > columns.size()) {
            throw new SQLException("column index " + i + " is out of range 1.." + columns.size(), "22023");
        }
        return columns.get(i - 1);
    }

    @Override public int getColumnCount() { return columns.size(); }
    @Override public boolean isAutoIncrement(int i) throws SQLException { column(i); return false; }
    @Override public boolean isCaseSensitive(int i) throws SQLException {
        int t = getColumnType(i);
        return t == Types.VARCHAR || t == Types.CHAR || t == Types.OTHER;
    }
    @Override public boolean isSearchable(int i) throws SQLException { column(i); return true; }
    @Override public boolean isCurrency(int i) throws SQLException { column(i); return false; }
    @Override public int isNullable(int i) throws SQLException { column(i); return columnNullableUnknown; }
    @Override public boolean isSigned(int i) throws SQLException {
        return switch (getColumnType(i)) {
            case Types.SMALLINT, Types.INTEGER, Types.BIGINT, Types.REAL, Types.DOUBLE, Types.NUMERIC -> true;
            default -> false;
        };
    }
    @Override public int getColumnDisplaySize(int i) throws SQLException {
        return switch (getColumnType(i)) {
            case Types.BOOLEAN -> 1;
            case Types.SMALLINT -> 6;
            case Types.INTEGER -> 11;
            case Types.BIGINT -> 20;
            case Types.REAL -> 15;
            case Types.DOUBLE -> 25;
            case Types.DATE -> 13;
            case Types.TIME -> 15;
            case Types.TIMESTAMP -> 29;
            case Types.TIMESTAMP_WITH_TIMEZONE -> 35;
            default -> Integer.MAX_VALUE;
        };
    }
    @Override public String getColumnLabel(int i) throws SQLException { return column(i).name(); }
    @Override public String getColumnName(int i) throws SQLException { return column(i).name(); }
    @Override public String getSchemaName(int i) throws SQLException { column(i); return ""; }
    @Override public int getPrecision(int i) throws SQLException {
        return switch (getColumnType(i)) {
            case Types.SMALLINT -> 5;
            case Types.INTEGER -> 10;
            case Types.BIGINT -> 19;
            case Types.REAL -> 8;
            case Types.DOUBLE -> 17;
            case Types.BOOLEAN -> 1;
            default -> 0;
        };
    }
    @Override public int getScale(int i) throws SQLException {
        int t = getColumnType(i);
        return t == Types.TIMESTAMP || t == Types.TIMESTAMP_WITH_TIMEZONE || t == Types.TIME ? 6 : 0;
    }
    @Override public String getTableName(int i) throws SQLException { column(i); return ""; }
    @Override public String getCatalogName(int i) throws SQLException { column(i); return ""; }
    @Override public int getColumnType(int i) throws SQLException { return Values.sqlType(column(i).type()); }
    @Override public String getColumnTypeName(int i) throws SQLException { return column(i).type(); }
    @Override public boolean isReadOnly(int i) throws SQLException { column(i); return false; }
    @Override public boolean isWritable(int i) throws SQLException { column(i); return true; }
    @Override public boolean isDefinitelyWritable(int i) throws SQLException { column(i); return false; }
    @Override public String getColumnClassName(int i) throws SQLException { return Values.className(column(i).type()); }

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
