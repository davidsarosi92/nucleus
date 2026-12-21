# bookshelf on Axum

> **New in 0.4.3.** A Rust application on nucleus whose settings come
> from the environment: Axum and Tokio, the `nucleus-client` crate, a
> pool of connections for writes and one for reads.

A bookshelf over HTTP — `GET /books` (`?author=`), `POST /books`,
`GET /books/{id}` — and `GET /about`, the settings as it runs with them:
each pool's server version, role and size, TLS.  A project of its own,
outside the repository's workspace, as an application is.

```sh
nucleus server ./mydb                      # a server, in another terminal
cd examples/axum
cargo run                                  # http://127.0.0.1:3000
cargo test                                 # against the server, through the router
```

## The settings

[`src/lib.rs`](src/lib.rs) (`Settings::from_env`) reads them:

| variable | what | default |
|---|---|---|
| `NUCLEUS_HOST`, `NUCLEUS_PORT` | the server | `127.0.0.1`, `20035` |
| `NUCLEUS_HOSTS` | a cluster's other members, `host:port,host:port`, tried after it | none |
| `NUCLEUS_DATABASE`, `NUCLEUS_USER`, `NUCLEUS_PASSWORD` | where, who | `nucleus`, `nucleus`, `nucleus` |
| `NUCLEUS_TLS_CA` | TLS, the server checked against the CA (PEM); `NUCLEUS_TLS=1` against Mozilla's roots | off |
| `NUCLEUS_TLS_CERT`, `NUCLEUS_TLS_KEY` | a client certificate: it logs its user in without a password | none |
| `NUCLEUS_POOL_SIZE` | connections in each pool | `10` |
| `NUCLEUS_CONNECT_TIMEOUT_MS` | how long to wait for a connection | `10000` |
| `PORT` | the HTTP port | `3000` |

The driver is blocking: each query runs on Tokio's blocking threads, on
a connection the pool lends it.  TLS is the `tls` feature (on by
default), the `nucleus-tls` module — AGPL-3.0-only, as it holds the
server's side too; built with `--no-default-features` the application
has none of it.

CI runs `cargo test` on this checkout's crates, plain and with TLS, a
client certificate and a cluster whose first member does not answer
(`scripts/driver-tests.sh <nucleus> apps`).
