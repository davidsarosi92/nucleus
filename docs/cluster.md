# A cluster

Several servers that keep one database in parts (*ranges*), each part on
several of them: more room and more speed than one machine has, and no
stop when one is lost.  What a server alone, or one with replicas, does is
in `DOCS.md`; this is how a cluster is started, filled and changed.  On
Kubernetes: `packaging/helm/nucleus/README.md`.

A cluster has **one database** (`CREATE DATABASE` is a single server's:
[databases](databases.md)); schemas divide it.

## Starting one

```sh
# the first node, once: the cluster is made
nucleus cluster init /var/lib/nucleus/n1 --address 10.0.0.1:20035 \
    --locality zone=a --timestamps hlc
nucleus server /var/lib/nucleus/n1 --listen 10.0.0.1:20035 --cluster-sql 10.0.0.1:20041 $TLS

# every other one: it joins by the address of any that is there
nucleus server /var/lib/nucleus/n2 --listen 10.0.0.2:20035 --cluster-sql 10.0.0.2:20041 \
    --join 10.0.0.1:20035 --locality zone=b $TLS
```

`$TLS` is `--tls-cert … --tls-key … --peer-tls-ca …`: nodes on several
machines speak only encrypted, each showing the others its certificate.
Three nodes are the fewest that go on when one is lost.  Each is started
again by the same command.

A node listens at two ports:

- **`--cluster-sql`** is where applications go, at any node: SQL on the
  cluster's tables, its roles and its passwords.
- **`--listen`** is the nodes' own.  Logins there are of that node's own
  small store, which holds none of the cluster's tables.

Start every node with **the same** `--user` and `NUCLEUS_PASSWORD` (in its
environment): the nodes log in to one another with them.  They open the
cluster's SQL too, until it has an administrator of its own; make one at
once, at any node:

```sh
nucleus sql -h 10.0.0.1:20041 -c "CREATE USER admin SUPERUSER PASSWORD '…'"
```

**Secrets.**  What `CREATE SECRET` keeps, a node seals under a key of its
own keyring: the others say `there is no key for secrets`.  Give every node
the same one at its first start, each a copy of the file, which it takes into
its keyring and removes:

```sh
openssl rand -hex 32 > secrets.key          # one for the cluster; keep it apart
nucleus server … --secrets-key /etc/nucleus/secrets.key
```

A node that has made a key of its own refuses another: begin so.

**PostgreSQL's protocol** (`--pg-compat`) and the other front ends
(`--web`, `--grpc`, `--mongo-compat`, `--console`) serve a node's own store,
not the cluster's tables: on a cluster, applications speak nucleus's own
protocol, at `--cluster-sql`.

**Certificates** are read when a node starts.  After renewing one, restart
the nodes, one at a time.

## Moving a database into it

`BACKUP` and `nucleus restore` make a server's directory again, not a
cluster.  A database goes into one in two steps: its schema as SQL, its
rows read from the old server by the new one.  The old server goes on
meanwhile; writes to it must stop before the rows are copied, or those
after are left behind.

**1. The schema.**

```sh
nucleus dump --schema -h old.internal -U nucleus > schema.sql
nucleus sql -h 10.0.0.1:20041 -U admin < schema.sql
```

It has the schemas, types, tables, indexes, views, functions and triggers;
not the roles, their grants and the secrets: make those by hand, as the
cluster's own administrator (above).

**2. The rows.**  The old server as a foreign server, each of its schemas
under a name:

```sql
CREATE SECRET old_pw VALUE '…';
CREATE SERVER old FOREIGN DATA WRAPPER nucleus
    OPTIONS (host 'old.internal', tls_pin '…');
CREATE USER MAPPING FOR CURRENT_USER SERVER old OPTIONS (user 'nucleus', secret 'old_pw');
SELECT reached, failed_at, message FROM nc_try_server('old');

ATTACH SERVER old AS old_app OPTIONS (schema 'app');
```

Then, a table at a time, those that others refer to first:

```sql
ALTER TABLE app.customer DISABLE TRIGGER USER;      -- what they did is in the rows already
INSERT INTO app.customer (id, name) OVERRIDING SYSTEM VALUE
    SELECT id, name FROM old_app.customer;           -- generated columns left out
ALTER TABLE app.customer ENABLE TRIGGER USER;

INSERT INTO app.orders SELECT * FROM old_app.orders WHERE id < 1000000;
INSERT INTO app.orders SELECT * FROM old_app.orders WHERE id >= 1000000;
```

A large table goes in parts, by its key: each `INSERT` is one transaction.
`OVERRIDING SYSTEM VALUE` keeps the numbers of a `GENERATED ALWAYS AS
IDENTITY` column.

**3. The sequences**, which counted elsewhere:

```sql
SELECT setval('app.customer_id_seq', max(id)) FROM app.customer;
SELECT setval('app.orders_id_seq', max(id)) FROM app.orders;
```

(`SELECT name, last_value FROM nc_catalog.sequences` at the old server has
them all.)

**4. Compared**, at both servers:

```sql
SELECT count(*), sum(total) FROM app.orders;
SELECT md5(string_agg(o::text, ',' ORDER BY id)) FROM app.orders o;   -- every value
```

Then `DETACH old_app; DROP SERVER old CASCADE; DROP SECRET old_pw;`.

> **Changed in 0.5.0.** `ATTACH SERVER … OPTIONS (schema '…')` works for
> another nucleus; before, it was refused (`22023`).

## Seeing what goes on

```sql
SELECT node_id, address, state, voters, leaders, silent_ms FROM nc_catalog.nodes;
```

**A node taken out** (`nucleus cluster decommission <node>`, or
`nc_decommission(node)`) first hands its ranges to the others.  How far it
is: its `state` is `decommissioning` and its `voters` — the ranges it is
still needed for — fall to 0; then it is `gone` and may be stopped.  What
it started with is the most `voters` it was seen with.  A range moves only
where there is another node to take it: with three nodes and three copies,
add one first.

**A node added** takes ranges over: its `voters` rise.

**A replica being made** (of a single server, `--replica-of`) does not
answer yet; its primary says how far it is.  `seeded_bytes` in
`nc_catalog.replication` is what was sent of the database's content, and
NULL once the replica has it all; from then on `lag_commits` and
`lag_seconds` say how far behind it is.

> **New in 0.5.0.** `nc_catalog.replication.seeded_bytes`.
