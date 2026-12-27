# nucleus

One database for SQL, documents, vectors, text search, time series and
graphs — with its own protocol, drivers for most languages, and an
embedded edition that runs inside an app.  Source, documentation and
issues: [github.com/davidsarosi92/nucleus](https://github.com/davidsarosi92/nucleus).

**Releases are previews for now, not for production use**: their formats
and protocol can still change (`docs/upgrading.md` says what an upgrade
keeps).

## Tags

- `<version>` (`0.3.0`, …): a release, amd64 and arm64.
- `latest`: the newest release.

The same image is on GitHub's registry: `ghcr.io/davidsarosi92/nucleus`.
Each tag carries its SBOM and build provenance (`docker buildx
imagetools inspect --format '{{json .SBOM}}' <image>`).

## Use

A shell on a database in memory:

```sh
docker run --rm -it nucleusdb/nucleus sql :memory:
```

A server, its data in a volume, the first password given (the server
refuses to start without one, or a database already claimed):

```sh
docker run -d --name nucleus -e NUCLEUS_PASSWORD=… -p 20035:20035 -v nucleus:/data nucleusdb/nucleus
docker exec -it nucleus nucleus sql -h localhost -U nucleus
```

`nucleus sql` asks for the password there (0.3.2 and later); without a
terminal, give it in `NCPASSWORD`: `docker exec -i -e NCPASSWORD=… nucleus
nucleus sql -h localhost -U nucleus < script.sql`.

Administrators may log in from anywhere, for the host is not local to a
container.  Say from where instead (0.5.0 and later):

```sh
docker run -d --name nucleus -e NUCLEUS_PASSWORD=… \
  -e NUCLEUS_SUPERUSER_FROM='local, 172.17.0.0/16' \
  -p 20035:20035 -v nucleus:/data nucleusdb/nucleus
```

PostgreSQL's protocol too, for psql and existing drivers:

```sh
docker run -d -e NUCLEUS_PASSWORD=… -p 20035:20035 -p 5432:5432 -v nucleus:/data \
  nucleusdb/nucleus server /data --listen 0.0.0.0:20035 --pg-compat 0.0.0.0:5432
```

The image: the static `nucleus` binary on distroless's static base — CA
certificates, time zones, a `/tmp`, the user 65532 owning `/data`,
nothing else.  `ENTRYPOINT nucleus`, `CMD server /data --listen
0.0.0.0:20035`; `nucleus --help` lists the rest.

## Licence

The database is AGPL-3.0-only; its drivers and client libraries are MIT.
The image carries the licence, `COPYRIGHT` and the third-party notices
in `/usr/share/doc/nucleus/`.
