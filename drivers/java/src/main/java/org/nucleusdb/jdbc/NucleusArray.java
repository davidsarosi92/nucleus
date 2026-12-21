// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.jdbc;

import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.SQLFeatureNotSupportedException;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/** An array value: its elements, as {@link Values#object} gives them. */
final class NucleusArray implements java.sql.Array {
    private final String elementType;
    private List<?> items;

    /** {@code type}: the array's type ({@code integer[]}) or its element's. */
    NucleusArray(String type, List<?> items) {
        this.elementType = type == null ? "text" : type.endsWith("[]") ? type.substring(0, type.length() - 2) : type;
        this.items = items;
    }

    private List<?> items() throws SQLException {
        if (items == null) throw new SQLException("the array is freed", "55000");
        return items;
    }

    @Override public String getBaseTypeName() { return elementType; }
    @Override public int getBaseType() { return Values.sqlType(elementType); }

    @Override
    public Object getArray() throws SQLException {
        return getArray(1, items().size());
    }

    @Override
    public Object getArray(Map<String, Class<?>> map) throws SQLException {
        return getArray();
    }

    @Override
    public Object getArray(long index, int count) throws SQLException {
        List<?> l = items();
        int from = (int) index - 1;
        if (from < 0 || count < 0 || from + count > l.size()) {
            throw new SQLException("array slice out of range", "2202E");
        }
        Object[] out;
        try {
            out = (Object[]) java.lang.reflect.Array.newInstance(Class.forName(Values.className(elementType)), count);
        } catch (ClassNotFoundException | ClassCastException | IllegalArgumentException e) {
            out = new Object[count];
        }
        for (int i = 0; i < count; i++) {
            Object v = Values.object(l.get(from + i), elementType);
            try {
                out[i] = v;
            } catch (ArrayStoreException e) {
                Object[] wider = new Object[count];
                System.arraycopy(out, 0, wider, 0, i);
                out = wider;
                out[i] = v;
            }
        }
        return out;
    }

    @Override
    public Object getArray(long index, int count, Map<String, Class<?>> map) throws SQLException {
        return getArray(index, count);
    }

    @Override
    public ResultSet getResultSet() throws SQLException {
        return getResultSet(1, items().size());
    }

    @Override
    public ResultSet getResultSet(Map<String, Class<?>> map) throws SQLException {
        return getResultSet();
    }

    @Override
    public ResultSet getResultSet(long index, int count) throws SQLException {
        List<?> l = items();
        List<List<Object>> rows = new ArrayList<>();
        for (int i = 0; i < count && index - 1 + i < l.size(); i++) {
            List<Object> row = new ArrayList<>(2);
            row.add(index + i);
            row.add(l.get((int) index - 1 + i));
            rows.add(row);
        }
        return NucleusResultSet.of(null, new String[][] {{"INDEX", "bigint"}, {"VALUE", elementType}}, rows);
    }

    @Override
    public ResultSet getResultSet(long index, int count, Map<String, Class<?>> map) throws SQLException {
        return getResultSet(index, count);
    }

    @Override
    public void free() {
        items = null;
    }

    @Override
    public String toString() {
        return items == null ? "(freed)" : Values.text(items);
    }

    static SQLException unsupported(String what) {
        return new SQLFeatureNotSupportedException(what);
    }
}
