# bookshelf on Express

> **New in 0.4.3.** A Node.js application on nucleus whose settings come
> from the environment and `.env`: Express 5, the `nucleus-db` driver, a
> pool of connections for writes and one for reads.

A bookshelf over HTTP — `GET /books` (`?author=`), `POST /books`,
`GET /books/:id` — and `GET /about`, the settings as it runs with them:
the server each pool settled on, its role, the pool's size, TLS.
TypeScript, run by Node as it is (22.18+), no build step.

```sh
nucleus server ./mydb                      # a server, in another terminal
cd examples/express
npm install
cp .env.example .env                       # and change what differs
npm start                                  # http://127.0.0.1:3000
npm test                                   # against the server, asked over HTTP
```

## The settings

[`.env.example`](.env.example) names each; [`src/config.ts`](src/config.ts)
reads them.  The environment's own variables win over `.env`'s.

| variable | what | default |
|---|---|---|
| `NUCLEUS_URL` | `nucleus://user@host:port/database` — for a cluster, its members: `nucleus://user@db1,db2,db3/nucleus` | `nucleus://nucleus@127.0.0.1:20035/nucleus` |
| `NUCLEUS_PASSWORD` | the password | the URL's, or `nucleus` |
| `NUCLEUS_TLS_CA` | TLS, the server checked against the CA (PEM); `NUCLEUS_TLS=1` against Node's | off |
| `NUCLEUS_TLS_CERT`, `NUCLEUS_TLS_KEY` | a client certificate: it logs its user in without a password | none |
| `NUCLEUS_POOL_SIZE` | connections in each pool | `10` |
| `NUCLEUS_CONNECT_TIMEOUT_MS` | how long to wait for a connection | `10000` |
| `PORT` | the HTTP port | `3000` |

A connection runs one query at a time: [`src/pool.ts`](src/pool.ts)
lends one to each request, up to the pool's size.  Writes go to the
primary (target `primary`), reads to a replica when the cluster has one
(`prefer-replica`); a replica may be a moment behind — a read that must
see a write just made goes to the primary, or waits for it
(`await reader.waitCommit(writer.lastCommit, 5000)`).

CI runs `npm test` on this checkout's driver, plain and with TLS, a
client certificate and a cluster whose first member does not answer
(`scripts/driver-tests.sh <nucleus> apps`).
