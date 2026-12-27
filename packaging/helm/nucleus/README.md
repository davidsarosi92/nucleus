# The nucleus Helm chart

[nucleus](https://nucleusdb.org/) — one database for SQL, documents,
vectors, text search, time series and graphs — on Kubernetes: a single
server, or a cluster of three nodes or more.

**nucleus's releases are previews for now, not for production use.**

Needs Kubernetes 1.27 and a storage class that makes volumes; the
Prometheus Operator only for `serviceMonitor` and `prometheusRule`.

## A single server

```sh
helm install nucleus oci://ghcr.io/davidsarosi92/charts/nucleus
```

One server, its database on a volume of 10 GiB, a random password kept in
a Secret; the notes printed say how to read it and how to connect.
`examples/single.yaml` is a larger one with backups and monitoring.

There is one pod: while it moves or restarts, the database is away.

## A cluster

Nodes that share the data as replicated ranges, SQL served on each
(`DOCS.md` §6.7).  It is made in two steps, because the first node's
directory has to be made once, before any node starts, and never again:

```sh
helm install nucleus <chart> -f cluster.yaml --set cluster.initialize=true --wait --wait-for-jobs
helm upgrade nucleus <chart> -f cluster.yaml --wait
kubectl exec -it nucleus-0 -- nucleus cluster nodes -h localhost:20041 -U nucleus
```

The first makes the first node's volume and runs `nucleus cluster init`
on it; the second starts every node.  `mode: cluster` alone never makes a
cluster: a first node whose volume was lost joins the others again as a
new node, rather than begin a second, empty cluster.

- **Not `helm rollback` to the first revision:** it is the one with no
  node running.  Upgrade with `cluster.initialize=false` to come back.
- **Fewer nodes:** move the last pod's node off first, then lower
  `cluster.replicas`:
  `nucleus cluster decommission <node> --wait -h localhost:20041 -U nucleus`
  in a pod, the node's number from `nucleus cluster nodes`.  A node let go
  may not come back: delete its claim (`data-nucleus-<n>`) before raising
  `cluster.replicas` again.
- **A node whose volume is lost** joins as a new one.  The old one stays
  listed until it is decommissioned, and holds an upgrade's end back
  (`docs/upgrading.md`).
- **Ready means started,** not caught up: `/health/ready` answers 200 on a
  node that cannot reach the others.  `cluster.minReadySeconds` leaves
  each restarted node some time before the next one.
- **One upgrade after another:** wait until the first is done
  (`kubectl rollout status statefulset/nucleus`) and `cluster.minReadySeconds`
  more.  Kubernetes counts a node younger than that as away, and an upgrade
  begun then restarts all such nodes at once: no data is lost, but for some
  seconds nothing is answered.
- **Zones:** the nodes are not told which zone they are in, so copies of a
  range may share one.

`examples/cluster.yaml` is one with TLS.  A release does not change from
`single` to `cluster`; move the data to a new release.

## The password

The server takes the administrator's name and password from the chart as
long as the database has no administrator of its own.  Once you make one
(`CREATE USER … SUPERUSER PASSWORD …`), only the database's users log in,
and the Secret no longer opens it — but a cluster's nodes still log in to
each other with it, so keep it.

- `auth.existingSecret` names a Secret of yours.  **Its password must not
  be empty:** without TLS the server runs with `--insecure` (below), which
  lets it start with the well-known default password when it is given none.
  The chart refuses an empty one where Helm can read the Secret; `helm
  template` and tools built on it cannot.  Leave no newline at its end:

  ```sh
  openssl rand -hex 24 | tr -d '\n' |
    kubectl create secret generic nucleus-admin --from-file=password=/dev/stdin
  ```

- `auth.superuserFrom: local` lets administrators in from the pod alone
  (`kubectl exec`), `'local, 10.0.0.0/8'` from a network too; a single
  server's.  **Without it a new database takes its administrator from any
  address that reaches it.**  Better: set it, and give programs roles that
  are no administrators.
- With `helm template`, Argo CD and the like, use `existingSecret`: a
  generated password would be another one at each rendering.
- A changed Secret is read at a pod's start.  In a cluster, nodes with
  different passwords do not reach each other: restart all pods at once
  (`kubectl delete pod -l app.kubernetes.io/instance=nucleus,app.kubernetes.io/component=server`).

## TLS

`tls.existingSecret` names a `kubernetes.io/tls` Secret.  A cluster's also
needs `ca.crt`: the nodes check each other against it, both ways, so the
certificate must name them (`*.<name>-headless.<namespace>.svc.cluster.local`,
beside the names clients use) and be good for a server and for a client
(cert-manager: `usages: [server auth, client auth]`).  Keep that authority
for the nodes: whoever has a certificate of it and the password is a node.
Clients that do not ask for TLS are still let in unencrypted.  Restart the
pods after renewing the certificate.

A cluster without TLS is refused: every row goes between its nodes over the
network.  `cluster.unencrypted: true` allows it, to try one out.

Without TLS the server is given `--insecure`: the kubelet reads the health
checks over the network, and nucleus serves them in plain HTTP beyond
loopback only when told to.  That flag also lifts the server's refusal of
the default password, of `--no-auth` and of a web console in plain HTTP;
the chart refuses the first two itself (`auth`, `extraArgs`).  Do not add
`--console` beyond loopback without TLS.

`/metrics` and the health checks ask for no password: anything that
reaches the pods reads them.

## Secrets

What `CREATE SECRET` keeps is sealed under a key of the server's.  Each node
of a cluster makes its own, and then only the node a secret was made on can
read it.  Give them all one, before the first start:

```sh
openssl rand -hex 32 | tr -d '\n' |
  kubectl create secret generic nucleus-secrets-key --from-file=secrets-key=/dev/stdin
```

and `cluster.secretsKeySecret: nucleus-secrets-key`.  A node that has a key of
its own already does not start with another.

## Storage

The database is `/data/db` on the volume, not `/data` as in the image's
own command: nucleus keeps the database's keys (`db.keyring`,
`db.root-key`) and the backup before an upgrade as files *beside* its
directory, and those must be on the volume too.  Leave room for that
backup, about the database's size, or set `server.upgradeBackup: "off"`.

`helm uninstall` keeps the volumes; delete the claims to delete the data.

## Upgrading nucleus

`helm upgrade` with a newer chart.  A single server's database is backed
up and moved to the new release's level at its first open; set
`server.upgrade: hold` to keep the way back open
(`docs/upgrading.md`).  A cluster is restarted node by node, at most one
release at a time; schema changes are refused until every node is new.

## Monitoring

`serviceMonitor.enabled` has Prometheus read every pod, under the job
`nucleus` that the alerts and the Grafana dashboard
(`monitoring/grafana/nucleus.json`) expect.  `prometheusRule.enabled`
adds the alerts of `monitoring/prometheus/nucleus.rules.yml`, the two on
disks replaced by two on this release's volumes.  Turn it on in one
release only: the others' rules would repeat its alerts.  With TLS, say
in `serviceMonitor.tlsConfig` how Prometheus checks the certificate.

## Values

`values.yaml` describes each one, `values.schema.json` checks them.
Anything else the server has a flag for (`nucleus --help`) goes in
`extraArgs`, with `extraEnv`, `extraVolumes`, `extraVolumeMounts` and
`service.extraPorts` for what it needs.

## Licence

AGPL-3.0-only, as the database: <https://github.com/davidsarosi92/nucleus>
(`LICENSE`, `COPYRIGHT`).
