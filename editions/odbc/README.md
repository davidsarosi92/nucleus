# nucleus-odbc

The bridge from [nucleus](https://github.com/davidsarosi92/nucleus) to
whatever has an ODBC driver: Oracle, DB2, others (PLAN.md §M30 A15).  A
program of its own, beside the server or on another machine: a vendor's
driver is loaded by it, never by the database, and each connection is a
process of its own, so a driver that falls takes one connection with it.

```sh
nucleus-odbc --check nucleus-odbc.conf
nucleus-odbc nucleus-odbc.conf          # listening on 127.0.0.1:20050
```

```
[erp]
connection = DRIVER={Oracle 23 ODBC driver};DBQ=//db.internal:1521/ERP
```

```sql
CREATE SERVER erp FOREIGN DATA WRAPPER odbc OPTIONS (host '127.0.0.1', dbname 'erp');
CREATE SECRET erp_pw VALUE '…';
CREATE USER MAPPING FOR reporting SERVER erp OPTIONS (user 'READER', secret 'erp_pw');
IMPORT FOREIGN SCHEMA "SALES" FROM SERVER erp INTO public;
```

- **What it needs**: an ODBC driver manager — Windows has one, elsewhere
  unixODBC — and the system's driver, from its vendor, under its terms.
  A Linux with glibc: a static program loads no driver.
- **What it opens** is the administrator's to say: the sources in its
  configuration.  Who connects names one of them, and logs in to it with a
  user and password of its own; the bridge keeps none.
- **Beyond this machine** it listens only with a certificate (`tls-cert`,
  `tls-key`).  How a driver secures its own link is that driver's: the
  database shows such a server as `bridged`, and `foreign_tls` refuses it
  where links must be encrypted or verified.

As a service, under a user of its own (systemd):

```ini
[Service]
ExecStart=/usr/local/bin/nucleus-odbc /etc/nucleus/nucleus-odbc.conf
DynamicUser=yes
ProtectSystem=strict
ProtectHome=yes
NoNewPrivileges=yes
Restart=on-failure
[Install]
WantedBy=multi-user.target
```

`nucleus-odbc.conf` names every setting.  AGPL-3.0-only.
