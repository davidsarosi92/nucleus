// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.hibernate;

import org.hibernate.dialect.Dialect;
import org.hibernate.engine.jdbc.dialect.spi.DialectResolutionInfo;
import org.hibernate.engine.jdbc.dialect.spi.DialectResolver;

/**
 * Picks {@link NucleusDialect} for a nucleus database (its JDBC driver's product name), so no
 * {@code hibernate.dialect} needs setting. A Java service: Hibernate finds it on the class path.
 */
public final class NucleusDialectResolver implements DialectResolver {
    @Override
    public Dialect resolveDialect(DialectResolutionInfo info) {
        return "nucleus".equalsIgnoreCase(info.getDatabaseName()) ? new NucleusDialect(info) : null;
    }
}
