// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.jdbc;

import java.sql.Connection;
import java.sql.DatabaseMetaData;
import java.sql.ResultSet;
import java.sql.RowIdLifetime;
import java.sql.SQLException;
import java.sql.Types;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Comparator;
import java.util.List;
import java.util.Locale;
import java.util.regex.Pattern;
import org.nucleusdb.Result;

/**
 * What the database is and holds, from nucleus's own catalog ({@code nc_catalog}): one
 * catalog (the database), one schema ({@code public}), its tables, columns, keys and indexes.
 */
final class NucleusDatabaseMetaData implements DatabaseMetaData {
    private final NucleusConnection connection;

    NucleusDatabaseMetaData(NucleusConnection connection) {
        this.connection = connection;
    }

    // What it is.

    @Override public String getDatabaseProductName() { return "nucleus"; }

    @Override
    public String getDatabaseProductVersion() {
        String v = connection.serverVersion();
        return v == null ? "" : v.replaceFirst("^nucleus\\s+", "");
    }

    private int versionPart(int i) {
        String[] parts = getDatabaseProductVersion().split("[^0-9]+");
        List<String> nums = new ArrayList<>();
        for (String p : parts) if (!p.isEmpty()) nums.add(p);
        return i < nums.size() ? Integer.parseInt(nums.get(i)) : 0;
    }

    @Override public int getDatabaseMajorVersion() { return versionPart(0); }
    @Override public int getDatabaseMinorVersion() { return versionPart(1); }
    @Override public String getDriverName() { return "nucleus JDBC"; }
    @Override public String getDriverVersion() { return NucleusDriver.VERSION; }
    @Override public int getDriverMajorVersion() { return NucleusDriver.MAJOR; }
    @Override public int getDriverMinorVersion() { return NucleusDriver.MINOR; }
    @Override public int getJDBCMajorVersion() { return 4; }
    @Override public int getJDBCMinorVersion() { return 2; }
    @Override public String getURL() { return connection.url(); }
    @Override public String getUserName() { return connection.user(); }
    @Override public Connection getConnection() { return connection; }
    @Override public boolean isReadOnly() throws SQLException { return connection.isReadOnly(); }

    // Names.

    @Override public boolean usesLocalFiles() { return false; }
    @Override public boolean usesLocalFilePerTable() { return false; }
    @Override public boolean supportsMixedCaseIdentifiers() { return false; }
    @Override public boolean storesUpperCaseIdentifiers() { return false; }
    @Override public boolean storesLowerCaseIdentifiers() { return true; }
    @Override public boolean storesMixedCaseIdentifiers() { return false; }
    @Override public boolean supportsMixedCaseQuotedIdentifiers() { return true; }
    @Override public boolean storesUpperCaseQuotedIdentifiers() { return false; }
    @Override public boolean storesLowerCaseQuotedIdentifiers() { return false; }
    @Override public boolean storesMixedCaseQuotedIdentifiers() { return false; }
    @Override public String getIdentifierQuoteString() { return "\""; }
    @Override public String getSQLKeywords() { return ""; }
    @Override public String getNumericFunctions() { return "abs,acos,asin,atan,atan2,ceiling,cos,cot,degrees,exp,floor,log,log10,mod,pi,power,radians,round,sign,sin,sqrt,tan,truncate"; }
    @Override public String getStringFunctions() { return "ascii,char,concat,lcase,left,length,ltrim,repeat,replace,right,rtrim,substring,ucase"; }
    @Override public String getSystemFunctions() { return "database,ifnull,user"; }
    @Override public String getTimeDateFunctions() { return "curdate,curtime,dayname,dayofmonth,dayofweek,dayofyear,hour,minute,month,monthname,now,quarter,second,week,year"; }
    @Override public String getSearchStringEscape() { return "\\"; }
    @Override public String getExtraNameCharacters() { return ""; }
    @Override public String getSchemaTerm() { return "schema"; }
    @Override public String getProcedureTerm() { return "function"; }
    @Override public String getCatalogTerm() { return "database"; }
    @Override public boolean isCatalogAtStart() { return true; }
    @Override public String getCatalogSeparator() { return "."; }

    // What it supports.

    @Override public boolean allProceduresAreCallable() { return false; }
    @Override public boolean allTablesAreSelectable() { return true; }
    @Override public boolean nullsAreSortedHigh() { return true; }
    @Override public boolean nullsAreSortedLow() { return false; }
    @Override public boolean nullsAreSortedAtStart() { return false; }
    @Override public boolean nullsAreSortedAtEnd() { return false; }
    @Override public boolean supportsAlterTableWithAddColumn() { return true; }
    @Override public boolean supportsAlterTableWithDropColumn() { return true; }
    @Override public boolean supportsColumnAliasing() { return true; }
    @Override public boolean nullPlusNonNullIsNull() { return true; }
    @Override public boolean supportsConvert() { return false; }
    @Override public boolean supportsConvert(int from, int to) { return false; }
    @Override public boolean supportsTableCorrelationNames() { return true; }
    @Override public boolean supportsDifferentTableCorrelationNames() { return false; }
    @Override public boolean supportsExpressionsInOrderBy() { return true; }
    @Override public boolean supportsOrderByUnrelated() { return true; }
    @Override public boolean supportsGroupBy() { return true; }
    @Override public boolean supportsGroupByUnrelated() { return true; }
    @Override public boolean supportsGroupByBeyondSelect() { return true; }
    @Override public boolean supportsLikeEscapeClause() { return true; }
    @Override public boolean supportsMultipleResultSets() { return true; }
    @Override public boolean supportsMultipleTransactions() { return true; }
    @Override public boolean supportsNonNullableColumns() { return true; }
    @Override public boolean supportsMinimumSQLGrammar() { return true; }
    @Override public boolean supportsCoreSQLGrammar() { return true; }
    @Override public boolean supportsExtendedSQLGrammar() { return false; }
    @Override public boolean supportsANSI92EntryLevelSQL() { return true; }
    @Override public boolean supportsANSI92IntermediateSQL() { return false; }
    @Override public boolean supportsANSI92FullSQL() { return false; }
    @Override public boolean supportsIntegrityEnhancementFacility() { return true; }
    @Override public boolean supportsOuterJoins() { return true; }
    @Override public boolean supportsFullOuterJoins() { return true; }
    @Override public boolean supportsLimitedOuterJoins() { return true; }
    @Override public boolean supportsSchemasInDataManipulation() { return true; }
    @Override public boolean supportsSchemasInProcedureCalls() { return false; }
    @Override public boolean supportsSchemasInTableDefinitions() { return true; }
    @Override public boolean supportsSchemasInIndexDefinitions() { return false; }
    @Override public boolean supportsSchemasInPrivilegeDefinitions() { return false; }
    @Override public boolean supportsCatalogsInDataManipulation() { return false; }
    @Override public boolean supportsCatalogsInProcedureCalls() { return false; }
    @Override public boolean supportsCatalogsInTableDefinitions() { return false; }
    @Override public boolean supportsCatalogsInIndexDefinitions() { return false; }
    @Override public boolean supportsCatalogsInPrivilegeDefinitions() { return false; }
    @Override public boolean supportsPositionedDelete() { return false; }
    @Override public boolean supportsPositionedUpdate() { return false; }
    @Override public boolean supportsSelectForUpdate() { return true; }
    @Override public boolean supportsStoredProcedures() { return false; }
    @Override public boolean supportsSubqueriesInComparisons() { return true; }
    @Override public boolean supportsSubqueriesInExists() { return true; }
    @Override public boolean supportsSubqueriesInIns() { return true; }
    @Override public boolean supportsSubqueriesInQuantifieds() { return true; }
    @Override public boolean supportsCorrelatedSubqueries() { return true; }
    @Override public boolean supportsUnion() { return true; }
    @Override public boolean supportsUnionAll() { return true; }
    @Override public boolean supportsOpenCursorsAcrossCommit() { return false; }
    @Override public boolean supportsOpenCursorsAcrossRollback() { return false; }
    @Override public boolean supportsOpenStatementsAcrossCommit() { return true; }
    @Override public boolean supportsOpenStatementsAcrossRollback() { return true; }
    @Override public int getMaxBinaryLiteralLength() { return 0; }
    @Override public int getMaxCharLiteralLength() { return 0; }
    @Override public int getMaxColumnNameLength() { return 63; }
    @Override public int getMaxColumnsInGroupBy() { return 0; }
    @Override public int getMaxColumnsInIndex() { return 32; }
    @Override public int getMaxColumnsInOrderBy() { return 0; }
    @Override public int getMaxColumnsInSelect() { return 0; }
    @Override public int getMaxColumnsInTable() { return 1600; }
    @Override public int getMaxConnections() { return 0; }
    @Override public int getMaxCursorNameLength() { return 0; }
    @Override public int getMaxIndexLength() { return 0; }
    @Override public int getMaxSchemaNameLength() { return 63; }
    @Override public int getMaxProcedureNameLength() { return 63; }
    @Override public int getMaxCatalogNameLength() { return 63; }
    @Override public int getMaxRowSize() { return 0; }
    @Override public boolean doesMaxRowSizeIncludeBlobs() { return false; }
    @Override public int getMaxStatementLength() { return 0; }
    @Override public int getMaxStatements() { return 0; }
    @Override public int getMaxTableNameLength() { return 63; }
    @Override public int getMaxTablesInSelect() { return 0; }
    @Override public int getMaxUserNameLength() { return 63; }
    @Override public int getDefaultTransactionIsolation() { return Connection.TRANSACTION_REPEATABLE_READ; }
    @Override public boolean supportsTransactions() { return true; }

    @Override
    public boolean supportsTransactionIsolationLevel(int level) {
        // Read committed and below run as snapshot isolation (stronger).
        return level != Connection.TRANSACTION_NONE;
    }

    @Override public boolean supportsDataDefinitionAndDataManipulationTransactions() { return true; }
    @Override public boolean supportsDataManipulationTransactionsOnly() { return false; }
    @Override public boolean dataDefinitionCausesTransactionCommit() { return false; }
    @Override public boolean dataDefinitionIgnoredInTransactions() { return false; }

    @Override
    public boolean supportsResultSetType(int type) {
        return type == ResultSet.TYPE_FORWARD_ONLY || type == ResultSet.TYPE_SCROLL_INSENSITIVE;
    }

    @Override
    public boolean supportsResultSetConcurrency(int type, int concurrency) {
        return supportsResultSetType(type) && concurrency == ResultSet.CONCUR_READ_ONLY;
    }

    @Override public boolean ownUpdatesAreVisible(int type) { return false; }
    @Override public boolean ownDeletesAreVisible(int type) { return false; }
    @Override public boolean ownInsertsAreVisible(int type) { return false; }
    @Override public boolean othersUpdatesAreVisible(int type) { return false; }
    @Override public boolean othersDeletesAreVisible(int type) { return false; }
    @Override public boolean othersInsertsAreVisible(int type) { return false; }
    @Override public boolean updatesAreDetected(int type) { return false; }
    @Override public boolean deletesAreDetected(int type) { return false; }
    @Override public boolean insertsAreDetected(int type) { return false; }
    @Override public boolean supportsBatchUpdates() { return true; }
    @Override public boolean supportsSavepoints() { return true; }
    @Override public boolean supportsNamedParameters() { return false; }
    @Override public boolean supportsMultipleOpenResults() { return false; }
    @Override public boolean supportsGetGeneratedKeys() { return true; }

    @Override
    public boolean supportsResultSetHoldability(int holdability) {
        return holdability == ResultSet.HOLD_CURSORS_OVER_COMMIT;
    }

    @Override public int getResultSetHoldability() { return ResultSet.HOLD_CURSORS_OVER_COMMIT; }
    @Override public int getSQLStateType() { return sqlStateSQL; }
    @Override public boolean locatorsUpdateCopy() { return true; }
    @Override public boolean supportsStatementPooling() { return false; }
    @Override public RowIdLifetime getRowIdLifetime() { return RowIdLifetime.ROWID_UNSUPPORTED; }
    @Override public boolean supportsStoredFunctionsUsingCallSyntax() { return false; }
    @Override public boolean autoCommitFailureClosesAllResultSets() { return false; }
    @Override public boolean generatedKeyAlwaysReturned() { return true; }
    @Override public boolean supportsRefCursors() { return false; }
    @Override public boolean supportsSharding() { return false; }

    // What it holds.

    private static final String SCHEMA = "public";

    /** A JDBC name pattern ({@code %}, {@code _}, {@code \} escaping) as a regex; null for any. */
    private static Pattern pattern(String p) {
        if (p == null || p.equals("%")) return null;
        StringBuilder b = new StringBuilder();
        for (int i = 0; i < p.length(); i++) {
            char c = p.charAt(i);
            if (c == '\\' && i + 1 < p.length()) {
                b.append(Pattern.quote(String.valueOf(p.charAt(++i))));
            } else if (c == '%') {
                b.append(".*");
            } else if (c == '_') {
                b.append('.');
            } else {
                b.append(Pattern.quote(String.valueOf(c)));
            }
        }
        return Pattern.compile(b.toString(), Pattern.DOTALL);
    }

    private static boolean matches(Pattern p, String name) {
        return p == null || p.matcher(name).matches();
    }

    /** The catalog and schema asked for are this database's. */
    private boolean ours(String catalog, String schemaPattern) {
        if (catalog != null && !catalog.isEmpty() && !catalog.equals(connection.database())) return false;
        return schemaPattern == null || matches(pattern(schemaPattern), SCHEMA);
    }

    private ResultSet rows(String[][] columns, List<List<Object>> rows) {
        return NucleusResultSet.of(null, columns, rows);
    }

    private static List<Object> row(Object... values) {
        return new ArrayList<>(Arrays.asList(values));
    }

    private Result query(String sql, Object... params) throws SQLException {
        return connection.catalog(sql, params);
    }

    private static final String[][] TABLES = {
        {"TABLE_CAT", "text"}, {"TABLE_SCHEM", "text"}, {"TABLE_NAME", "text"}, {"TABLE_TYPE", "text"},
        {"REMARKS", "text"}, {"TYPE_CAT", "text"}, {"TYPE_SCHEM", "text"}, {"TYPE_NAME", "text"},
        {"SELF_REFERENCING_COL_NAME", "text"}, {"REF_GENERATION", "text"},
    };

    /** Whether the server has views: from 0.5.0 (no error on one before: {@code owner} is then the outer query's). */
    private boolean hasViews() throws SQLException {
        Object n = query("SELECT (SELECT count(*) FROM nc_catalog.schemas WHERE owner IS DISTINCT FROM '') "
                + "FROM (SELECT '' AS owner) AS none").rows().get(0).get(0);
        return ((Number) n).longValue() != 0;
    }

    @Override
    public ResultSet getTables(String catalog, String schemaPattern, String tableNamePattern, String[] types)
            throws SQLException {
        List<List<Object>> out = new ArrayList<>();
        if (ours(catalog, schemaPattern)) {
            List<String> want = types == null ? null : Arrays.stream(types).map(t -> t.toUpperCase(Locale.ROOT)).toList();
            Pattern p = pattern(tableNamePattern);
            if (want == null || want.contains("TABLE")) {
                for (List<Object> r : query("SELECT name, comment FROM nc_catalog.tables ORDER BY name").rows()) {
                    String name = (String) r.get(0);
                    if (matches(p, name)) {
                        out.add(row(connection.database(), SCHEMA, name, "TABLE", r.get(1), null, null, null, null, null));
                    }
                }
            }
            if ((want == null || want.contains("VIEW")) && hasViews()) {
                for (List<Object> r : query("SELECT name, comment FROM nc_catalog.views WHERE schema_name = 'public' ORDER BY name").rows()) {
                    String name = (String) r.get(0);
                    if (matches(p, name)) {
                        out.add(row(connection.database(), SCHEMA, name, "VIEW", r.get(1), null, null, null, null, null));
                    }
                }
            }
            if (want == null || want.contains("SEQUENCE")) {
                for (List<Object> r : query("SELECT name FROM nc_catalog.sequences ORDER BY name").rows()) {
                    String name = (String) r.get(0);
                    if (matches(p, name)) {
                        out.add(row(connection.database(), SCHEMA, name, "SEQUENCE", null, null, null, null, null, null));
                    }
                }
            }
        }
        out.sort(Comparator.comparing((List<Object> r) -> (String) r.get(3)).thenComparing(r -> (String) r.get(2)));
        return rows(TABLES, out);
    }

    @Override
    public ResultSet getSchemas() {
        return rows(new String[][] {{"TABLE_SCHEM", "text"}, {"TABLE_CATALOG", "text"}},
                List.of(row(SCHEMA, connection.database())));
    }

    @Override
    public ResultSet getSchemas(String catalog, String schemaPattern) {
        List<List<Object>> out = new ArrayList<>();
        if (ours(catalog, schemaPattern)) out.add(row(SCHEMA, connection.database()));
        return rows(new String[][] {{"TABLE_SCHEM", "text"}, {"TABLE_CATALOG", "text"}}, out);
    }

    @Override
    public ResultSet getCatalogs() throws SQLException {
        // The server's databases this user may enter (from 0.5.0), and where it is: a branch is none of them.
        java.util.TreeSet<String> names = new java.util.TreeSet<>(List.of(connection.database()));
        if (hasViews()) {
            for (List<Object> r : query("SELECT name FROM nc_catalog.databases").rows()) names.add((String) r.get(0));
        }
        List<List<Object>> out = new ArrayList<>();
        for (String n : names) out.add(row(n));
        return rows(new String[][] {{"TABLE_CAT", "text"}}, out);
    }

    @Override
    public ResultSet getTableTypes() {
        return rows(new String[][] {{"TABLE_TYPE", "text"}}, List.of(row("SEQUENCE"), row("TABLE"), row("VIEW")));
    }

    private static final String[][] COLUMNS = {
        {"TABLE_CAT", "text"}, {"TABLE_SCHEM", "text"}, {"TABLE_NAME", "text"}, {"COLUMN_NAME", "text"},
        {"DATA_TYPE", "integer"}, {"TYPE_NAME", "text"}, {"COLUMN_SIZE", "integer"}, {"BUFFER_LENGTH", "integer"},
        {"DECIMAL_DIGITS", "integer"}, {"NUM_PREC_RADIX", "integer"}, {"NULLABLE", "integer"}, {"REMARKS", "text"},
        {"COLUMN_DEF", "text"}, {"SQL_DATA_TYPE", "integer"}, {"SQL_DATETIME_SUB", "integer"},
        {"CHAR_OCTET_LENGTH", "integer"}, {"ORDINAL_POSITION", "integer"}, {"IS_NULLABLE", "text"},
        {"SCOPE_CATALOG", "text"}, {"SCOPE_SCHEMA", "text"}, {"SCOPE_TABLE", "text"},
        {"SOURCE_DATA_TYPE", "smallint"}, {"IS_AUTOINCREMENT", "text"}, {"IS_GENERATEDCOLUMN", "text"},
    };

    /** A type's size and digits: {@code varchar(20)} → 20; {@code numeric(10,2)} → 10, 2. */
    private static int[] size(String type, int sqlType) {
        int p = type.indexOf('(');
        if (p >= 0 && type.indexOf(')', p) > p) {
            String[] parts = type.substring(p + 1, type.indexOf(')', p)).split(",");
            try {
                int a = Integer.parseInt(parts[0].trim());
                int b = parts.length > 1 ? Integer.parseInt(parts[1].trim()) : 0;
                return new int[] {a, b};
            } catch (NumberFormatException e) {
                // not a size
            }
        }
        return switch (sqlType) {
            case Types.BOOLEAN -> new int[] {1, 0};
            case Types.SMALLINT -> new int[] {5, 0};
            case Types.INTEGER -> new int[] {10, 0};
            case Types.BIGINT -> new int[] {19, 0};
            case Types.REAL -> new int[] {8, 8};
            case Types.DOUBLE -> new int[] {17, 17};
            case Types.NUMERIC -> new int[] {1000, 0};
            case Types.DATE -> new int[] {13, 0};
            case Types.TIME -> new int[] {15, 6};
            case Types.TIMESTAMP -> new int[] {29, 6};
            case Types.TIMESTAMP_WITH_TIMEZONE -> new int[] {35, 6};
            default -> new int[] {Integer.MAX_VALUE, 0};
        };
    }

    @Override
    public ResultSet getColumns(String catalog, String schemaPattern, String tableNamePattern, String columnNamePattern)
            throws SQLException {
        List<List<Object>> out = new ArrayList<>();
        if (ours(catalog, schemaPattern)) {
            Pattern tp = pattern(tableNamePattern);
            Pattern cp = pattern(columnNamePattern);
            Result r = query("SELECT table_name, name, type, nullable, default_expr, position, comment, generated "
                    + "FROM nc_catalog.columns"
                    + (hasViews() ? " UNION ALL SELECT view_name, name, type, true, NULL, position, NULL, NULL "
                            + "FROM nc_catalog.view_columns WHERE schema_name = 'public'" : "")
                    + " ORDER BY 1, 6");
            for (List<Object> c : r.rows()) {
                String table = (String) c.get(0);
                String name = (String) c.get(1);
                if (!matches(tp, table) || !matches(cp, name)) continue;
                String type = (String) c.get(2);
                int sqlType = Values.sqlType(type);
                int[] size = size(type, sqlType);
                boolean nullable = Boolean.TRUE.equals(c.get(3));
                String def = (String) c.get(4);
                Object generated = c.get(7);
                boolean auto = def != null && def.startsWith("nextval(") || "identity".equalsIgnoreCase(String.valueOf(generated));
                boolean isGenerated = generated != null && !auto && !String.valueOf(generated).isEmpty();
                int radix = sqlType == Types.REAL || sqlType == Types.DOUBLE ? 2 : 10;
                out.add(row(connection.database(), SCHEMA, table, name, sqlType, Values.base(type).isEmpty() ? type : type,
                        size[0], null, size[1], radix, nullable ? columnNullable : columnNoNulls, c.get(6), def,
                        null, null, sqlType == Types.VARCHAR || sqlType == Types.CHAR ? size[0] : null,
                        ((Number) c.get(5)).intValue(), nullable ? "YES" : "NO", null, null, null, null,
                        auto ? "YES" : "NO", isGenerated ? "YES" : "NO"));
            }
        }
        return rows(COLUMNS, out);
    }

    private static final String[][] PRIMARY_KEYS = {
        {"TABLE_CAT", "text"}, {"TABLE_SCHEM", "text"}, {"TABLE_NAME", "text"}, {"COLUMN_NAME", "text"},
        {"KEY_SEQ", "smallint"}, {"PK_NAME", "text"},
    };

    @Override
    public ResultSet getPrimaryKeys(String catalog, String schema, String table) throws SQLException {
        List<List<Object>> out = new ArrayList<>();
        if (ours(catalog, schema == null ? null : schema.replace("\\", "\\\\"))) {
            Result r = query("SELECT table_name, name, columns FROM nc_catalog.indexes WHERE is_primary"
                    + (table == null ? "" : " AND table_name = $1") + " ORDER BY table_name",
                    table == null ? new Object[0] : new Object[] {table});
            for (List<Object> i : r.rows()) {
                List<?> cols = (List<?>) i.get(2);
                for (int k = 0; k < cols.size(); k++) {
                    out.add(row(connection.database(), SCHEMA, i.get(0), cols.get(k), (short) (k + 1), i.get(1)));
                }
            }
        }
        out.sort(Comparator.comparing((List<Object> r) -> (String) r.get(3)));
        return rows(PRIMARY_KEYS, out);
    }

    private static final String[][] INDEX_INFO = {
        {"TABLE_CAT", "text"}, {"TABLE_SCHEM", "text"}, {"TABLE_NAME", "text"}, {"NON_UNIQUE", "boolean"},
        {"INDEX_QUALIFIER", "text"}, {"INDEX_NAME", "text"}, {"TYPE", "smallint"}, {"ORDINAL_POSITION", "smallint"},
        {"COLUMN_NAME", "text"}, {"ASC_OR_DESC", "text"}, {"CARDINALITY", "bigint"}, {"PAGES", "bigint"},
        {"FILTER_CONDITION", "text"},
    };

    @Override
    public ResultSet getIndexInfo(String catalog, String schema, String table, boolean unique, boolean approximate)
            throws SQLException {
        List<List<Object>> out = new ArrayList<>();
        if (ours(catalog, schema == null ? null : schema.replace("\\", "\\\\"))) {
            Result r = query("SELECT table_name, name, columns, is_unique, orderings FROM nc_catalog.indexes"
                    + (table == null ? "" : " WHERE table_name = $1") + " ORDER BY name",
                    table == null ? new Object[0] : new Object[] {table});
            for (List<Object> i : r.rows()) {
                boolean isUnique = Boolean.TRUE.equals(i.get(3));
                if (unique && !isUnique) continue;
                List<?> cols = (List<?>) i.get(2);
                List<?> orders = i.get(4) instanceof List<?> l ? l : List.of();
                for (int k = 0; k < cols.size(); k++) {
                    Object o = k < orders.size() ? orders.get(k) : null;
                    String dir = o != null && o.toString().toLowerCase(Locale.ROOT).contains("desc") ? "D" : "A";
                    out.add(row(connection.database(), SCHEMA, i.get(0), !isUnique, null, i.get(1),
                            tableIndexOther, (short) (k + 1), cols.get(k), dir, null, null, null));
                }
            }
        }
        out.sort(Comparator.comparing((List<Object> r) -> (Boolean) r.get(3))
                .thenComparing(r -> (String) r.get(5)).thenComparing(r -> (Short) r.get(7)));
        return rows(INDEX_INFO, out);
    }

    private static final String[][] KEYS = {
        {"PKTABLE_CAT", "text"}, {"PKTABLE_SCHEM", "text"}, {"PKTABLE_NAME", "text"}, {"PKCOLUMN_NAME", "text"},
        {"FKTABLE_CAT", "text"}, {"FKTABLE_SCHEM", "text"}, {"FKTABLE_NAME", "text"}, {"FKCOLUMN_NAME", "text"},
        {"KEY_SEQ", "smallint"}, {"UPDATE_RULE", "smallint"}, {"DELETE_RULE", "smallint"}, {"FK_NAME", "text"},
        {"PK_NAME", "text"}, {"DEFERRABILITY", "smallint"},
    };

    private static short rule(Object action) {
        String a = action == null ? "" : action.toString().toLowerCase(Locale.ROOT);
        return switch (a) {
            case "cascade" -> (short) importedKeyCascade;
            case "set null" -> (short) importedKeySetNull;
            case "set default" -> (short) importedKeySetDefault;
            case "restrict" -> (short) importedKeyRestrict;
            default -> (short) importedKeyNoAction;
        };
    }

    /** Foreign keys from {@code fkTable} and to {@code pkTable} (null: any). */
    private ResultSet keys(String catalog, String schema, String pkTable, String fkTable, boolean byFk) throws SQLException {
        List<List<Object>> out = new ArrayList<>();
        if (ours(catalog, schema == null ? null : schema.replace("\\", "\\\\"))) {
            Result r = query("SELECT table_name, name, columns, referenced_table, referenced_columns, on_delete, on_update "
                    + "FROM nc_catalog.foreign_keys");
            Result pks = query("SELECT table_name, name FROM nc_catalog.indexes WHERE is_primary");
            for (List<Object> k : r.rows()) {
                if (fkTable != null && !fkTable.equals(k.get(0))) continue;
                if (pkTable != null && !pkTable.equals(k.get(3))) continue;
                Object pkName = pks.rows().stream().filter(p -> p.get(0).equals(k.get(3))).map(p -> p.get(1)).findFirst().orElse(null);
                List<?> from = (List<?>) k.get(2);
                List<?> to = (List<?>) k.get(4);
                for (int i = 0; i < from.size(); i++) {
                    out.add(row(connection.database(), SCHEMA, k.get(3), i < to.size() ? to.get(i) : null,
                            connection.database(), SCHEMA, k.get(0), from.get(i), (short) (i + 1),
                            rule(k.get(6)), rule(k.get(5)), k.get(1), pkName, (short) importedKeyNotDeferrable));
                }
            }
        }
        // Imported: by the referenced table; exported and cross: by the referencing one.
        int table = byFk ? 6 : 2;
        out.sort(Comparator.comparing((List<Object> r) -> (String) r.get(table)).thenComparing(r -> (String) r.get(11))
                .thenComparing(r -> (Short) r.get(8)));
        return rows(KEYS, out);
    }

    @Override
    public ResultSet getImportedKeys(String catalog, String schema, String table) throws SQLException {
        return keys(catalog, schema, null, table, false);
    }

    @Override
    public ResultSet getExportedKeys(String catalog, String schema, String table) throws SQLException {
        return keys(catalog, schema, table, null, true);
    }

    @Override
    public ResultSet getCrossReference(String parentCatalog, String parentSchema, String parentTable,
                                       String foreignCatalog, String foreignSchema, String foreignTable) throws SQLException {
        return keys(foreignCatalog, foreignSchema, parentTable, foreignTable, true);
    }

    private static final String[][] TYPE_INFO = {
        {"TYPE_NAME", "text"}, {"DATA_TYPE", "integer"}, {"PRECISION", "integer"}, {"LITERAL_PREFIX", "text"},
        {"LITERAL_SUFFIX", "text"}, {"CREATE_PARAMS", "text"}, {"NULLABLE", "smallint"}, {"CASE_SENSITIVE", "boolean"},
        {"SEARCHABLE", "smallint"}, {"UNSIGNED_ATTRIBUTE", "boolean"}, {"FIXED_PREC_SCALE", "boolean"},
        {"AUTO_INCREMENT", "boolean"}, {"LOCAL_TYPE_NAME", "text"}, {"MINIMUM_SCALE", "smallint"},
        {"MAXIMUM_SCALE", "smallint"}, {"SQL_DATA_TYPE", "integer"}, {"SQL_DATETIME_SUB", "integer"},
        {"NUM_PREC_RADIX", "integer"},
    };

    @Override
    public ResultSet getTypeInfo() {
        Object[][] types = {
            {"boolean", Types.BOOLEAN, 1, null, null, null},
            {"smallint", Types.SMALLINT, 5, null, null, null},
            {"integer", Types.INTEGER, 10, null, null, null},
            {"bigint", Types.BIGINT, 19, null, null, null},
            {"real", Types.REAL, 8, null, null, null},
            {"double precision", Types.DOUBLE, 17, null, null, null},
            {"numeric", Types.NUMERIC, 1000, null, null, "precision,scale"},
            {"character", Types.CHAR, 10485760, "'", "'", "length"},
            {"varchar", Types.VARCHAR, 10485760, "'", "'", "length"},
            {"text", Types.VARCHAR, Integer.MAX_VALUE, "'", "'", null},
            {"bytea", Types.BINARY, Integer.MAX_VALUE, "'\\x", "'", null},
            {"date", Types.DATE, 13, "'", "'", null},
            {"time", Types.TIME, 15, "'", "'", null},
            {"timestamp", Types.TIMESTAMP, 29, "'", "'", null},
            {"timestamptz", Types.TIMESTAMP_WITH_TIMEZONE, 35, "'", "'", null},
            {"interval", Types.OTHER, 49, "'", "'", null},
            {"uuid", Types.OTHER, 36, "'", "'", null},
            {"jsonb", Types.OTHER, Integer.MAX_VALUE, "'", "'", null},
            {"inet", Types.OTHER, 43, "'", "'", null},
        };
        List<List<Object>> out = new ArrayList<>();
        for (Object[] t : types) {
            int sqlType = (Integer) t[1];
            boolean number = sqlType == Types.SMALLINT || sqlType == Types.INTEGER || sqlType == Types.BIGINT
                    || sqlType == Types.REAL || sqlType == Types.DOUBLE || sqlType == Types.NUMERIC;
            out.add(row(t[0], sqlType, t[2], t[3], t[4], t[5], (short) typeNullable,
                    sqlType == Types.VARCHAR || sqlType == Types.CHAR, (short) typeSearchable, !number, false,
                    false, t[0], (short) 0, (short) (sqlType == Types.NUMERIC ? 1000 : 0), null, null,
                    number ? 10 : null));
        }
        out.sort(Comparator.comparing((List<Object> r) -> (Integer) r.get(1)));
        return rows(TYPE_INFO, out);
    }

    // What nucleus does not have through JDBC: empty, with JDBC's columns.

    private ResultSet empty(String... names) {
        String[][] cs = new String[names.length][];
        for (int i = 0; i < names.length; i++) cs[i] = new String[] {names[i], "text"};
        return rows(cs, List.of());
    }

    @Override
    public ResultSet getProcedures(String catalog, String schemaPattern, String procedureNamePattern) {
        return empty("PROCEDURE_CAT", "PROCEDURE_SCHEM", "PROCEDURE_NAME", "RESERVED1", "RESERVED2", "RESERVED3",
                "REMARKS", "PROCEDURE_TYPE", "SPECIFIC_NAME");
    }

    @Override
    public ResultSet getProcedureColumns(String catalog, String schemaPattern, String procedureNamePattern, String columnNamePattern) {
        return empty("PROCEDURE_CAT", "PROCEDURE_SCHEM", "PROCEDURE_NAME", "COLUMN_NAME", "COLUMN_TYPE", "DATA_TYPE",
                "TYPE_NAME", "PRECISION", "LENGTH", "SCALE", "RADIX", "NULLABLE", "REMARKS", "COLUMN_DEF",
                "SQL_DATA_TYPE", "SQL_DATETIME_SUB", "CHAR_OCTET_LENGTH", "ORDINAL_POSITION", "IS_NULLABLE", "SPECIFIC_NAME");
    }

    @Override
    public ResultSet getColumnPrivileges(String catalog, String schema, String table, String columnNamePattern) {
        return empty("TABLE_CAT", "TABLE_SCHEM", "TABLE_NAME", "COLUMN_NAME", "GRANTOR", "GRANTEE", "PRIVILEGE", "IS_GRANTABLE");
    }

    @Override
    public ResultSet getTablePrivileges(String catalog, String schemaPattern, String tableNamePattern) {
        return empty("TABLE_CAT", "TABLE_SCHEM", "TABLE_NAME", "GRANTOR", "GRANTEE", "PRIVILEGE", "IS_GRANTABLE");
    }

    @Override
    public ResultSet getBestRowIdentifier(String catalog, String schema, String table, int scope, boolean nullable) {
        return empty("SCOPE", "COLUMN_NAME", "DATA_TYPE", "TYPE_NAME", "COLUMN_SIZE", "BUFFER_LENGTH", "DECIMAL_DIGITS", "PSEUDO_COLUMN");
    }

    @Override
    public ResultSet getVersionColumns(String catalog, String schema, String table) {
        return empty("SCOPE", "COLUMN_NAME", "DATA_TYPE", "TYPE_NAME", "COLUMN_SIZE", "BUFFER_LENGTH", "DECIMAL_DIGITS", "PSEUDO_COLUMN");
    }

    @Override
    public ResultSet getUDTs(String catalog, String schemaPattern, String typeNamePattern, int[] types) {
        return empty("TYPE_CAT", "TYPE_SCHEM", "TYPE_NAME", "CLASS_NAME", "DATA_TYPE", "REMARKS", "BASE_TYPE");
    }

    @Override
    public ResultSet getSuperTypes(String catalog, String schemaPattern, String typeNamePattern) {
        return empty("TYPE_CAT", "TYPE_SCHEM", "TYPE_NAME", "SUPERTYPE_CAT", "SUPERTYPE_SCHEM", "SUPERTYPE_NAME");
    }

    @Override
    public ResultSet getSuperTables(String catalog, String schemaPattern, String tableNamePattern) {
        return empty("TABLE_CAT", "TABLE_SCHEM", "TABLE_NAME", "SUPERTABLE_NAME");
    }

    @Override
    public ResultSet getAttributes(String catalog, String schemaPattern, String typeNamePattern, String attributeNamePattern) {
        return empty("TYPE_CAT", "TYPE_SCHEM", "TYPE_NAME", "ATTR_NAME", "DATA_TYPE", "ATTR_TYPE_NAME", "ATTR_SIZE",
                "DECIMAL_DIGITS", "NUM_PREC_RADIX", "NULLABLE", "REMARKS", "ATTR_DEF", "SQL_DATA_TYPE",
                "SQL_DATETIME_SUB", "CHAR_OCTET_LENGTH", "ORDINAL_POSITION", "IS_NULLABLE", "SCOPE_CATALOG",
                "SCOPE_SCHEMA", "SCOPE_TABLE", "SOURCE_DATA_TYPE");
    }

    @Override
    public ResultSet getClientInfoProperties() {
        return empty("NAME", "MAX_LEN", "DEFAULT_VALUE", "DESCRIPTION");
    }

    @Override
    public ResultSet getFunctions(String catalog, String schemaPattern, String functionNamePattern) {
        return empty("FUNCTION_CAT", "FUNCTION_SCHEM", "FUNCTION_NAME", "REMARKS", "FUNCTION_TYPE", "SPECIFIC_NAME");
    }

    @Override
    public ResultSet getFunctionColumns(String catalog, String schemaPattern, String functionNamePattern, String columnNamePattern) {
        return empty("FUNCTION_CAT", "FUNCTION_SCHEM", "FUNCTION_NAME", "COLUMN_NAME", "COLUMN_TYPE", "DATA_TYPE",
                "TYPE_NAME", "PRECISION", "LENGTH", "SCALE", "RADIX", "NULLABLE", "REMARKS", "CHAR_OCTET_LENGTH",
                "ORDINAL_POSITION", "IS_NULLABLE", "SPECIFIC_NAME");
    }

    @Override
    public ResultSet getPseudoColumns(String catalog, String schemaPattern, String tableNamePattern, String columnNamePattern) {
        return empty("TABLE_CAT", "TABLE_SCHEM", "TABLE_NAME", "COLUMN_NAME", "DATA_TYPE", "COLUMN_SIZE",
                "DECIMAL_DIGITS", "NUM_PREC_RADIX", "COLUMN_USAGE", "REMARKS", "CHAR_OCTET_LENGTH", "IS_NULLABLE");
    }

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
