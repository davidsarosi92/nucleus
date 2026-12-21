# bookshelf as a Python service

> **New in 0.4.3.** A Python service on nucleus whose settings come from
> a TOML file and the environment: the `nucleus-db` driver and the
> standard library alone (`http.server`, `tomllib`).

A bookshelf over HTTP — `GET /books` (`?author=`), `POST /books`,
`GET /books/<id>` — and `GET /about`, the settings as it runs with them:
the server each pool settled on, its role, the pool's size, TLS.
Python 3.11+.

```sh
nucleus server ./mydb                      # a server, in another terminal
cd examples/python-service
pip install nucleus-db
python3 bookshelf.py                       # http://127.0.0.1:8000
python3 -m unittest test_bookshelf         # against the server, asked over HTTP
```

## The settings

[`bookshelf.toml`](bookshelf.toml) holds them (`--config` names another
file); the environment's variables win over it, so one file serves every
place the service runs and the password stays out of it:

| variable | the file's | what |
|---|---|---|
| `NUCLEUS_URL` | `nucleus.url` | `nucleus://user@host:port/database` — for a cluster, its members |
| `NUCLEUS_PASSWORD` | `nucleus.password` | the password |
| `NUCLEUS_TLS_CA` | `nucleus.tls_ca` | TLS, the server checked against the CA (PEM); `NUCLEUS_TLS=1`, `nucleus.tls = true` against the system's |
| `NUCLEUS_TLS_CERT`, `NUCLEUS_TLS_KEY` | `nucleus.tls_cert`, `nucleus.tls_key` | a client certificate: it logs its user in without a password |
| `NUCLEUS_CONNECT_TIMEOUT` | `nucleus.timeout` | seconds to wait for a connection |
| `NUCLEUS_POOL_SIZE` | `pool.size` | connections in each pool |
| `PORT` | `http.port` | the HTTP port |

Every key of `[nucleus]` but `url` goes to `nucleus.connect` as it is
(`drivers/python/README.md`).  Writes go to the primary, reads to a
replica when the cluster has one (`prefer-replica`).

CI runs the test on this checkout's driver, plain and with TLS, a client
certificate and a cluster whose first member does not answer
(`scripts/driver-tests.sh <nucleus> apps`).
