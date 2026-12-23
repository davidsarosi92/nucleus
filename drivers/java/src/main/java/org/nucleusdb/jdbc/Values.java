// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.jdbc;

import java.math.BigDecimal;
import java.math.BigInteger;
import java.net.InetAddress;
import java.nio.charset.StandardCharsets;
import java.sql.Date;
import java.sql.SQLException;
import java.sql.Time;
import java.sql.Timestamp;
import java.sql.Types;
import java.time.Duration;
import java.time.Instant;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.LocalTime;
import java.time.OffsetDateTime;
import java.time.OffsetTime;
import java.time.ZoneId;
import java.time.ZoneOffset;
import java.time.ZonedDateTime;
import java.time.format.DateTimeFormatter;
import java.time.format.DateTimeFormatterBuilder;
import java.time.temporal.ChronoField;
import java.util.Calendar;
import java.util.List;
import java.util.Locale;
import java.util.UUID;
import org.nucleusdb.Cidr;
import org.nucleusdb.Ext;
import org.nucleusdb.Inet;
import org.nucleusdb.Interval;
import org.nucleusdb.Json;

/** Between the driver's values (see {@link org.nucleusdb.NucleusClient}) and JDBC's. */
final class Values {
    private Values() {}

    /** The {@link Types} of a column type's name. */
    static int sqlType(String type) {
        String t = base(type);
        if (t.endsWith("[]")) return Types.ARRAY;
        return switch (t) {
            case "boolean", "bool" -> Types.BOOLEAN;
            case "smallint", "int2" -> Types.SMALLINT;
            case "integer", "int", "int4" -> Types.INTEGER;
            case "bigint", "int8" -> Types.BIGINT;
            case "real", "float4" -> Types.REAL;
            case "double precision", "float8", "float" -> Types.DOUBLE;
            case "numeric", "decimal" -> Types.NUMERIC;
            case "text", "varchar", "character varying" -> Types.VARCHAR;
            case "character", "char", "bpchar" -> Types.CHAR;
            case "bytea" -> Types.BINARY;
            case "date" -> Types.DATE;
            case "time" -> Types.TIME;
            case "timestamp" -> Types.TIMESTAMP;
            case "timestamptz", "timestamp with time zone" -> Types.TIMESTAMP_WITH_TIMEZONE;
            default -> Types.OTHER;
        };
    }

    /** A type's name without its modifiers: {@code numeric(10,2)} → {@code numeric}. */
    static String base(String type) {
        if (type == null) return "";
        String t = type.toLowerCase(Locale.ROOT).trim();
        int p = t.indexOf('(');
        if (p >= 0) {
            int q = t.indexOf(')', p);
            t = (t.substring(0, p) + (q >= 0 ? t.substring(q + 1) : "")).trim();
        }
        return t;
    }

    /** The class {@link #object} gives for a column type. */
    static String className(String type) {
        return switch (sqlType(type)) {
            case Types.BOOLEAN -> "java.lang.Boolean";
            case Types.SMALLINT -> "java.lang.Short";
            case Types.INTEGER -> "java.lang.Integer";
            case Types.BIGINT -> "java.lang.Long";
            case Types.REAL -> "java.lang.Float";
            case Types.DOUBLE -> "java.lang.Double";
            case Types.NUMERIC -> "java.math.BigDecimal";
            case Types.VARCHAR, Types.CHAR -> "java.lang.String";
            case Types.BINARY -> "[B";
            case Types.DATE -> "java.sql.Date";
            case Types.TIME -> "java.sql.Time";
            case Types.TIMESTAMP, Types.TIMESTAMP_WITH_TIMEZONE -> "java.sql.Timestamp";
            case Types.ARRAY -> "java.sql.Array";
            default -> switch (base(type)) {
                case "uuid" -> "java.util.UUID";
                case "json", "jsonb" -> "java.lang.String";
                case "interval" -> "org.nucleusdb.Interval";
                default -> "java.lang.Object";
            };
        };
    }

    /** {@code getObject(i)}: JDBC's classes for dates and times, a JSON value's text. */
    static Object object(Object v, String type) {
        if (v == null) return null;
        if (v instanceof LocalDate d) return Date.valueOf(d);
        if (v instanceof LocalTime t) return Time.valueOf(t);
        if (v instanceof LocalDateTime t) return Timestamp.valueOf(t);
        if (v instanceof OffsetDateTime t) return Timestamp.from(t.toInstant());
        if (v instanceof Json j) return j.text();
        if (v instanceof Short s && sqlType(type) == Types.SMALLINT) return s;
        if (v instanceof List<?> l) return new NucleusArray(type, l);
        return v;
    }

    /** A parameter as the driver sends it. */
    static Object param(Object v) throws SQLException {
        if (v == null) return null;
        if (v instanceof Date d) return d.toLocalDate();
        if (v instanceof Time t) return t.toLocalTime();
        // An instant as text with its offset, as pgjdbc sends it: a timestamptz
        // takes the instant, a timestamp the wall clock — whatever the
        // session's zone (a server before 0.4.0 has only UTC).
        if (v instanceof Timestamp t) return stamped(t.toInstant(), ZoneId.systemDefault());
        if (v instanceof java.util.Date d) return stamped(d.toInstant(), ZoneId.systemDefault());
        if (v instanceof Calendar c) return stamped(c.toInstant(), c.getTimeZone().toZoneId());
        if (v instanceof ZonedDateTime z) return z.toOffsetDateTime();
        if (v instanceof OffsetTime t) return t.withOffsetSameInstant(ZoneOffset.UTC).toLocalTime();
        if (v instanceof Character c) return c.toString();
        if (v instanceof Byte b) return (long) b;
        if (v instanceof BigInteger b) return new BigDecimal(b);
        if (v instanceof Enum<?> e) return e.name();
        if (v instanceof java.sql.Array a) return a.getArray();
        if (v instanceof java.sql.Blob b) return b.getBytes(1, (int) b.length());
        if (v instanceof java.sql.Clob c) return c.getSubString(1, (int) c.length());
        if (v instanceof java.net.URL u) return u.toString();
        return v;
    }

    /** {@code instant} as text: the wall clock of {@code zone} and its offset. */
    static String stamped(Instant instant, ZoneId zone) {
        return text(instant.atZone(zone).toOffsetDateTime());
    }

    /** A value converted to {@code type} (for {@link java.sql.Types} in {@code setObject}). */
    static Object param(Object v, int type) throws SQLException {
        if (v == null) return null;
        try {
            return switch (type) {
                case Types.BOOLEAN, Types.BIT -> toBoolean(v);
                case Types.TINYINT, Types.SMALLINT -> (short) toLong(v);
                case Types.INTEGER -> (int) toLong(v);
                case Types.BIGINT -> toLong(v);
                case Types.REAL, Types.FLOAT -> (float) toDouble(v);
                case Types.DOUBLE -> toDouble(v);
                case Types.NUMERIC, Types.DECIMAL -> toBigDecimal(v);
                case Types.CHAR, Types.VARCHAR, Types.LONGVARCHAR, Types.NCHAR, Types.NVARCHAR,
                        Types.LONGNVARCHAR, Types.CLOB, Types.NCLOB -> v instanceof String ? v : text(param(v));
                case Types.DATE -> toLocalDate(v);
                case Types.TIME -> toLocalTime(v);
                case Types.TIMESTAMP -> toLocalDateTime(v);
                case Types.TIMESTAMP_WITH_TIMEZONE -> toOffsetDateTime(v);
                default -> param(v);
            };
        } catch (RuntimeException e) {
            throw new SQLException("cannot convert " + v.getClass().getSimpleName() + " to SQL type " + type, "22023", e);
        }
    }

    /** A value's text, as {@code getString} gives it. */
    static String text(Object v) {
        if (v == null) return null;
        if (v instanceof String s) return s;
        if (v instanceof Json j) return j.text();
        if (v instanceof byte[] b) return hex(b);
        if (v instanceof LocalDateTime t) return TIMESTAMP.format(t);
        if (v instanceof OffsetDateTime t) return TIMESTAMP.format(t.toLocalDateTime()) + offset(t.getOffset());
        if (v instanceof LocalTime t) return TIME.format(t);
        if (v instanceof BigDecimal d) return d.toPlainString();
        if (v instanceof Inet i) return i.toString();
        if (v instanceof Cidr c) return c.toString();
        if (v instanceof Ext e) return new String(e.data(), StandardCharsets.UTF_8);
        if (v instanceof Interval iv) return interval(iv);
        if (v instanceof List<?> l) {
            StringBuilder b = new StringBuilder("{");
            for (int i = 0; i < l.size(); i++) {
                if (i > 0) b.append(',');
                Object x = l.get(i);
                if (x == null) {
                    b.append("NULL");
                } else {
                    String s = text(x);
                    boolean plain = !s.isEmpty() && s.chars().noneMatch(ch -> ",{}\"\\\u0085".indexOf(ch) >= 0
                            || Character.isWhitespace(ch) || Character.isSpaceChar(ch))
                            && !s.equalsIgnoreCase("null");
                    b.append(plain ? s : '"' + s.replace("\\", "\\\\").replace("\"", "\\\"") + '"');
                }
            }
            return b.append('}').toString();
        }
        return v.toString();
    }

    private static final DateTimeFormatter TIME = new DateTimeFormatterBuilder()
            .appendPattern("HH:mm:ss")
            .optionalStart().appendFraction(ChronoField.MICRO_OF_SECOND, 0, 6, true).optionalEnd()
            .toFormatter(Locale.ROOT);
    private static final DateTimeFormatter TIMESTAMP = new DateTimeFormatterBuilder()
            .appendPattern("uuuu-MM-dd ")
            .append(TIME)
            .toFormatter(Locale.ROOT);

    private static String offset(ZoneOffset o) {
        int s = o.getTotalSeconds();
        String sign = s < 0 ? "-" : "+";
        s = Math.abs(s);
        String out = sign + String.format(Locale.ROOT, "%02d", s / 3600);
        if (s % 3600 != 0) out += String.format(Locale.ROOT, ":%02d", s / 60 % 60);
        if (s % 60 != 0) out += String.format(Locale.ROOT, ":%02d", s % 60);
        return out;
    }

    /** As the server prints it: {@code 1 year -2 mons +3 days 04:05:06}, a part after a negative one with its sign. */
    private static String interval(Interval iv) {
        StringBuilder b = new StringBuilder();
        int[] parts = {iv.months() / 12, iv.months() % 12, iv.days()};
        String[] units = {" year", " mon", " day"};
        boolean negative = false;
        for (int i = 0; i < parts.length; i++) {
            int n = parts[i];
            if (n == 0) continue;
            if (b.length() > 0) b.append(' ');
            if (negative && n > 0) b.append('+');
            b.append(n).append(units[i]).append(n == 1 ? "" : "s");
            negative = n < 0;
        }
        long us = iv.micros();
        if (us != 0 || b.length() == 0) {
            if (b.length() > 0) b.append(' ');
            if (us < 0) b.append('-');
            else if (negative) b.append('+');
            // (Unsigned: the least long has no positive.)
            long t = Math.abs(us), s = Long.divideUnsigned(t, 1_000_000L), f = Long.remainderUnsigned(t, 1_000_000L);
            b.append(String.format(Locale.ROOT, "%02d:%02d:%02d", s / 3600, s / 60 % 60, s % 60));
            if (f != 0) b.append(String.format(Locale.ROOT, ".%06d", f).replaceAll("0+$", ""));
        }
        return b.toString();
    }

    private static String hex(byte[] b) {
        StringBuilder s = new StringBuilder(2 + b.length * 2).append("\\x");
        for (byte x : b) s.append(Character.forDigit((x >> 4) & 15, 16)).append(Character.forDigit(x & 15, 16));
        return s.toString();
    }

    static boolean toBoolean(Object v) {
        if (v instanceof Boolean b) return b;
        if (v instanceof Number n) return n.doubleValue() != 0;
        String s = v.toString().trim().toLowerCase(Locale.ROOT);
        return switch (s) {
            case "t", "true", "y", "yes", "on", "1" -> true;
            case "f", "false", "n", "no", "off", "0" -> false;
            default -> throw new IllegalArgumentException("not a boolean: " + s);
        };
    }

    static long toLong(Object v) {
        if (v instanceof Long || v instanceof Integer || v instanceof Short || v instanceof Byte) return ((Number) v).longValue();
        if (v instanceof BigDecimal d) return d.setScale(0, java.math.RoundingMode.DOWN).longValueExact();
        if (v instanceof Number n) return (long) n.doubleValue();
        if (v instanceof Boolean b) return b ? 1 : 0;
        return new BigDecimal(v.toString().trim()).setScale(0, java.math.RoundingMode.DOWN).longValueExact();
    }

    static double toDouble(Object v) {
        if (v instanceof Number n) return n.doubleValue();
        if (v instanceof Boolean b) return b ? 1 : 0;
        return Double.parseDouble(v.toString().trim());
    }

    static BigDecimal toBigDecimal(Object v) {
        if (v instanceof BigDecimal d) return d;
        if (v instanceof Long || v instanceof Integer || v instanceof Short || v instanceof Byte) return BigDecimal.valueOf(((Number) v).longValue());
        if (v instanceof BigInteger b) return new BigDecimal(b);
        if (v instanceof Number n) return new BigDecimal(n.toString());
        if (v instanceof Boolean b) return b ? BigDecimal.ONE : BigDecimal.ZERO;
        return new BigDecimal(v.toString().trim());
    }

    static LocalDate toLocalDate(Object v) {
        if (v instanceof LocalDate d) return d;
        if (v instanceof LocalDateTime t) return t.toLocalDate();
        if (v instanceof OffsetDateTime t) return t.atZoneSameInstant(ZoneId.systemDefault()).toLocalDate();
        if (v instanceof Date d) return d.toLocalDate();
        if (v instanceof Timestamp t) return t.toLocalDateTime().toLocalDate();
        if (v instanceof Instant i) return LocalDate.ofInstant(i, ZoneId.systemDefault());
        return LocalDate.parse(v.toString().trim());
    }

    static LocalTime toLocalTime(Object v) {
        if (v instanceof LocalTime t) return t;
        if (v instanceof LocalDateTime t) return t.toLocalTime();
        if (v instanceof OffsetDateTime t) return t.atZoneSameInstant(ZoneId.systemDefault()).toLocalTime();
        if (v instanceof Time t) return t.toLocalTime();
        if (v instanceof Timestamp t) return t.toLocalDateTime().toLocalTime();
        return LocalTime.parse(v.toString().trim());
    }

    /** A timestamptz as the JVM's local time; a timestamp as it is. */
    static LocalDateTime toLocalDateTime(Object v) {
        if (v instanceof LocalDateTime t) return t;
        if (v instanceof OffsetDateTime t) return t.atZoneSameInstant(ZoneId.systemDefault()).toLocalDateTime();
        if (v instanceof LocalDate d) return d.atStartOfDay();
        if (v instanceof Timestamp t) return t.toLocalDateTime();
        if (v instanceof Date d) return d.toLocalDate().atStartOfDay();
        if (v instanceof Instant i) return LocalDateTime.ofInstant(i, ZoneId.systemDefault());
        if (v instanceof ZonedDateTime z) return z.withZoneSameInstant(ZoneId.systemDefault()).toLocalDateTime();
        return LocalDateTime.parse(v.toString().trim().replace(' ', 'T'));
    }

    /** A timestamp (a local time) is the JVM's zone's. */
    static OffsetDateTime toOffsetDateTime(Object v) {
        if (v instanceof OffsetDateTime t) return t;
        if (v instanceof LocalDateTime t) return t.atZone(ZoneId.systemDefault()).toOffsetDateTime();
        if (v instanceof LocalDate d) return d.atStartOfDay(ZoneId.systemDefault()).toOffsetDateTime();
        if (v instanceof Timestamp t) return t.toInstant().atOffset(ZoneOffset.UTC);
        if (v instanceof Instant i) return i.atOffset(ZoneOffset.UTC);
        if (v instanceof ZonedDateTime z) return z.toOffsetDateTime();
        return OffsetDateTime.parse(v.toString().trim().replace(' ', 'T'));
    }

    static Instant toInstant(Object v) {
        if (v instanceof OffsetDateTime t) return t.toInstant();
        if (v instanceof LocalDateTime t) return t.atZone(ZoneId.systemDefault()).toInstant();
        if (v instanceof LocalDate d) return d.atStartOfDay(ZoneId.systemDefault()).toInstant();
        if (v instanceof Instant i) return i;
        return toOffsetDateTime(v).toInstant();
    }

    /** {@code getObject(i, type)}. */
    @SuppressWarnings("unchecked")
    static <T> T as(Object v, Class<T> type, String columnType) throws SQLException {
        if (v == null) return null;
        try {
            Object out;
            if (type.isInstance(v) && !(v instanceof List<?>)) out = v;
            else if (type == String.class) out = text(v);
            else if (type == Boolean.class) out = toBoolean(v);
            else if (type == Integer.class) out = (int) toLong(v);
            else if (type == Long.class) out = toLong(v);
            else if (type == Short.class) out = (short) toLong(v);
            else if (type == Byte.class) out = (byte) toLong(v);
            else if (type == Double.class) out = toDouble(v);
            else if (type == Float.class) out = (float) toDouble(v);
            else if (type == BigDecimal.class) out = toBigDecimal(v);
            else if (type == BigInteger.class) out = toBigDecimal(v).toBigInteger();
            else if (type == LocalDate.class) out = toLocalDate(v);
            else if (type == LocalTime.class) out = toLocalTime(v);
            else if (type == LocalDateTime.class) out = toLocalDateTime(v);
            else if (type == OffsetDateTime.class) out = toOffsetDateTime(v);
            else if (type == ZonedDateTime.class) out = toOffsetDateTime(v).toZonedDateTime();
            else if (type == Instant.class) out = toInstant(v);
            else if (type == OffsetTime.class) out = toLocalTime(v).atOffset(ZoneOffset.UTC);
            else if (type == Date.class) out = Date.valueOf(toLocalDate(v));
            else if (type == Time.class) out = Time.valueOf(toLocalTime(v));
            else if (type == Timestamp.class) out = Timestamp.from(toInstant(v));
            else if (type == java.util.Date.class) out = new java.util.Date(toInstant(v).toEpochMilli());
            else if (type == UUID.class) out = UUID.fromString(text(v));
            else if (type == byte[].class) out = v instanceof Ext e ? e.data() : text(v).getBytes(StandardCharsets.UTF_8);
            else if (type == Duration.class && v instanceof Interval iv) out = Duration.ofDays(iv.days()).plusNanos(iv.micros() * 1000);
            else if (type == java.sql.Array.class && v instanceof List<?> l) out = new NucleusArray(columnType, l);
            else if (type == InetAddress.class && v instanceof Inet i) out = i.address();
            else if (type.isArray() && v instanceof List<?> l) out = l.toArray((Object[]) java.lang.reflect.Array.newInstance(type.getComponentType(), 0));
            else if (type == Object.class) out = object(v, columnType);
            else if (type.isEnum()) out = enumOf(type, text(v));
            else throw new SQLException("cannot convert " + columnType + " to " + type.getName(), "22023");
            return (T) out;
        } catch (RuntimeException e) {
            throw new SQLException("cannot convert " + columnType + " to " + type.getName() + ": " + e.getMessage(), "22023", e);
        }
    }

    @SuppressWarnings({"unchecked", "rawtypes"})
    private static Object enumOf(Class<?> type, String name) {
        return Enum.valueOf((Class) type, name);
    }
}
