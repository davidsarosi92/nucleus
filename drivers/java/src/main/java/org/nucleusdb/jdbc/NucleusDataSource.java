// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.jdbc;

import java.io.PrintWriter;
import java.sql.Connection;
import java.sql.SQLException;
import java.sql.SQLFeatureNotSupportedException;
import java.util.Properties;
import java.util.logging.Logger;
import javax.sql.DataSource;

/**
 * A data source of new connections to one URL (a pool such as HikariCP keeps them; Spring
 * Boot makes one from {@code spring.datasource.url}).
 */
public final class NucleusDataSource implements DataSource {
    private String url = "jdbc:nucleus://127.0.0.1/nucleus";
    private final Properties properties = new Properties();
    private int loginTimeout;
    private PrintWriter log;

    public NucleusDataSource() {}

    public NucleusDataSource(String url) {
        setUrl(url);
    }

    public void setUrl(String url) {
        if (!url.startsWith(NucleusDriver.PREFIX)) {
            throw new IllegalArgumentException("not a nucleus JDBC URL: " + url);
        }
        this.url = url;
    }

    public String getUrl() { return url; }
    public void setUser(String user) { properties.setProperty("user", user); }
    public void setPassword(String password) { properties.setProperty("password", password); }

    /** Any other driver property ({@link NucleusDriver}). */
    public void setProperty(String name, String value) { properties.setProperty(name, value); }

    @Override
    public Connection getConnection() throws SQLException {
        return getConnection(null, null);
    }

    @Override
    public Connection getConnection(String user, String password) throws SQLException {
        Properties p = new Properties();
        p.putAll(properties);
        if (user != null) p.setProperty("user", user);
        if (password != null) p.setProperty("password", password);
        if (loginTimeout > 0 && p.getProperty("timeout") == null) {
            p.setProperty("timeout", String.valueOf(loginTimeout * 1000));
        }
        return new NucleusDriver().connect(url, p);
    }

    @Override public PrintWriter getLogWriter() { return log; }
    @Override public void setLogWriter(PrintWriter out) { log = out; }
    @Override public void setLoginTimeout(int seconds) { loginTimeout = seconds; }
    @Override public int getLoginTimeout() { return loginTimeout; }

    @Override
    public Logger getParentLogger() throws SQLFeatureNotSupportedException {
        throw new SQLFeatureNotSupportedException("the driver does not log");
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
