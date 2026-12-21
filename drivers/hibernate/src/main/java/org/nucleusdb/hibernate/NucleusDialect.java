// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.hibernate;

import java.sql.Types;
import org.hibernate.boot.model.TypeContributions;
import org.hibernate.dialect.DatabaseVersion;
import org.hibernate.dialect.PostgreSQLDialect;
import org.hibernate.dialect.PostgreSQLDriverKind;
import org.hibernate.engine.jdbc.dialect.spi.DialectResolutionInfo;
import org.hibernate.service.ServiceRegistry;
import org.hibernate.tool.schema.extract.internal.SequenceInformationExtractorLegacyImpl;
import org.hibernate.tool.schema.extract.spi.SequenceInformationExtractor;
import org.hibernate.type.descriptor.jdbc.BlobJdbcType;
import org.hibernate.type.descriptor.jdbc.ClobJdbcType;
import org.hibernate.type.descriptor.jdbc.spi.JdbcTypeRegistry;

/**
 * Hibernate's dialect for nucleus (through its JDBC driver, {@code jdbc:nucleus://…}).
 *
 * <p>nucleus's SQL is PostgreSQL's in what Hibernate writes — its types, {@code RETURNING},
 * sequences, identity columns, {@code ON CONFLICT}, JSON — so this is PostgreSQL's dialect with
 * what nucleus does its own way: large objects are {@code bytea} and {@code text} values (there
 * is no {@code oid} store), and the catalog is nucleus's ({@code nc_catalog}).
 */
public class NucleusDialect extends PostgreSQLDialect {
    /** The PostgreSQL whose SQL nucleus speaks (its pg-compat module says 16). */
    private static final DatabaseVersion SPEAKS = DatabaseVersion.make(16);

    private final DatabaseVersion nucleusVersion;

    public NucleusDialect() {
        this(DatabaseVersion.make(0, 4));
    }

    public NucleusDialect(DialectResolutionInfo info) {
        this(DatabaseVersion.make(info.getDatabaseMajorVersion(), info.getDatabaseMinorVersion()));
    }

    public NucleusDialect(DatabaseVersion nucleusVersion) {
        // Not pgjdbc: values bound as Java types, JSON and the like as text cast in SQL.
        super(SPEAKS, PostgreSQLDriverKind.OTHER);
        this.nucleusVersion = nucleusVersion;
    }

    /** The nucleus server's version (the dialect's own, {@link #getVersion()}, is PostgreSQL's). */
    public DatabaseVersion getNucleusVersion() {
        return nucleusVersion;
    }

    @Override
    protected String columnType(int sqlTypeCode) {
        return switch (sqlTypeCode) {
            // No large-object store: the bytes and the text are in the row.
            case Types.BLOB -> "bytea";
            case Types.CLOB, Types.NCLOB -> "text";
            default -> super.columnType(sqlTypeCode);
        };
    }

    @Override
    protected String castType(int sqlTypeCode) {
        return switch (sqlTypeCode) {
            case Types.BLOB -> "bytea";
            case Types.CLOB, Types.NCLOB -> "text";
            default -> super.castType(sqlTypeCode);
        };
    }

    @Override
    public void contributeTypes(TypeContributions typeContributions, ServiceRegistry serviceRegistry) {
        super.contributeTypes(typeContributions, serviceRegistry);
        JdbcTypeRegistry types = typeContributions.getTypeConfiguration().getJdbcTypeRegistry();
        // @Lob values travel as byte arrays and strings.
        types.addDescriptor(Types.BLOB, BlobJdbcType.PRIMITIVE_ARRAY_BINDING);
        types.addDescriptor(Types.CLOB, ClobJdbcType.STRING_BINDING);
        types.addDescriptor(Types.NCLOB, ClobJdbcType.STRING_BINDING);
    }

    @Override
    public String getQuerySequencesString() {
        return "SELECT NULL AS sequence_catalog, 'public' AS sequence_schema, name AS sequence_name, "
                + "start_value, min_value AS minimum_value, max_value AS maximum_value, "
                + "increment_by AS increment FROM nc_catalog.sequences";
    }

    @Override
    public SequenceInformationExtractor getSequenceInformationExtractor() {
        return SequenceInformationExtractorLegacyImpl.INSTANCE;
    }

    /** {@code ALTER TABLE t …}: nucleus has no {@code ALTER TABLE IF EXISTS}. */
    @Override
    public boolean supportsIfExistsAfterAlterTable() {
        return false;
    }

    /**
     * Foreign keys are not dropped one by one before their tables: {@code DROP
     * TABLE IF EXISTS t CASCADE} drops the constraints referencing them (and
     * no {@code ALTER TABLE} of a table not there yet fails).
     */
    @Override
    public boolean dropConstraints() {
        return false;
    }

    @Override
    public boolean useConnectionToCreateLob() {
        return false;
    }
}
