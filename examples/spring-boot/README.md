# bookshelf on Spring Boot

> **New in 0.4.3.** An application on nucleus whose settings come from
> the environment: Spring Boot 4, Spring Data JPA over the Hibernate
> dialect, the JDBC driver, HikariCP.

A bookshelf over HTTP — `GET /books` (`?author=`), `POST /books`,
`GET /books/{id}` — and `GET /about`, the settings as it runs with
them: the server its connections settled on, its role, the pool, TLS.

```sh
nucleus server ./mydb                      # a server, in another terminal
cd examples/spring-boot
mvn spring-boot:run                        # http://127.0.0.1:8080
curl -X POST localhost:8080/books -H 'Content-Type: application/json' \
  -d '{"title": "Égig érő fa", "author": "Lázár Ervin", "published": "1976-05-01"}'
curl localhost:8080/books
mvn test                                   # the same against the server, asked over HTTP
```

## The settings

[`application.properties`](src/main/resources/application.properties)
names each, its value from the environment with a default that reaches a
local server:

| variable | what | default |
|---|---|---|
| `NUCLEUS_JDBC_URL` | the whole URL — for a cluster, its members: `jdbc:nucleus://db1,db2,db3/nucleus?target=primary` | from the three below |
| `NUCLEUS_HOST`, `NUCLEUS_PORT`, `NUCLEUS_DATABASE` | one server | `127.0.0.1`, `20035`, `nucleus` |
| `NUCLEUS_USER`, `NUCLEUS_PASSWORD` | who | `nucleus`, `nucleus` |
| `NUCLEUS_POOL_SIZE` | HikariCP's connections | `10` |
| `NUCLEUS_CONNECT_TIMEOUT_MS` | how long to wait for a connection | `10000` |
| `SPRING_PROFILES_ACTIVE=tls` and `NUCLEUS_TLS_CA` | TLS, the server checked against the CA (PEM) | off |
| `SPRING_PROFILES_ACTIVE=tls,mtls`, `NUCLEUS_TLS_CERT`, `NUCLEUS_TLS_KEY` | a client certificate too: it logs its user in without a password | off |
| `PORT` | the HTTP port | `8080` |

The driver's own settings go to it as connection properties
(`spring.datasource.hikari.data-source-properties.*`, the names of the
URL's parameters: `drivers/java/README.md`).  The schema is
[`schema.sql`](src/main/resources/schema.sql), run at start; Hibernate
then validates the entity against it (`ddl-auto=validate`).

Built against the published `org.nucleusdb:nucleus-hibernate`; CI runs
`mvn test` on this checkout's drivers, plain and with TLS, a client
certificate and a cluster URL whose first member does not answer
(`scripts/driver-tests.sh <nucleus> apps`).
