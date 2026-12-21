// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.example.bookshelf;

import java.sql.Connection;
import java.sql.SQLException;
import java.util.LinkedHashMap;
import java.util.Map;
import javax.sql.DataSource;
import com.zaxxer.hikari.HikariDataSource;
import org.nucleusdb.NucleusClient;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.RestController;

/**
 * GET /about: the settings as the application runs with them — the
 * server a connection settled on (of a cluster's members, the one its
 * target asked for), its role, the pool's size, whether TLS is on.
 */
@RestController
public class AboutController {
    private final DataSource dataSource;

    public AboutController(DataSource dataSource) {
        this.dataSource = dataSource;
    }

    @GetMapping("/about")
    public Map<String, Object> about() throws SQLException {
        Map<String, Object> out = new LinkedHashMap<>();
        try (Connection c = dataSource.getConnection()) {
            // The JDBC connection unwrapped: the driver's own client.
            NucleusClient db = c.unwrap(NucleusClient.class);
            out.put("server", db.serverVersion());
            out.put("host", db.serverHost() + ":" + db.serverPort());
            out.put("role", switch (db.role()) {
                case NucleusClient.ROLE_PRIMARY -> "primary";
                case NucleusClient.ROLE_REPLICA -> "replica";
                case NucleusClient.ROLE_READ_ONLY -> "read-only";
                default -> "unknown";
            });
            out.put("user", c.getMetaData().getUserName());
        }
        if (dataSource instanceof HikariDataSource h) {
            out.put("pool", h.getMaximumPoolSize());
            out.put("applicationName", h.getDataSourceProperties().getProperty("applicationName"));
            out.put("tls", Boolean.parseBoolean(h.getDataSourceProperties().getProperty("tls", "false")));
        }
        return out;
    }
}
