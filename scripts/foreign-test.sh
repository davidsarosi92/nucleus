#!/bin/sh
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# The tests of the connectors to other systems against real servers, in
# Docker on free ports of this machine, one system after the other, each
# removed at its end.
#
#   scripts/foreign-test.sh [mysql] [clickhouse] [trino] [sqlserver] [odbc] [-- cargo test's arguments]
#
# ODBC (the bridge, and PostgreSQL's and SQLite's drivers) runs only when
# named: it needs unixODBC and the two on this machine (Debian: unixodbc
# odbc-postgresql libsqliteodbc; Homebrew: unixodbc psqlodbc sqliteodbc).
# SQL Server runs only when named, and only for who has read Microsoft's
# terms for its image and says so: ACCEPT_EULA=Y (the free Developer
# edition, for development and tests).
set -eu
cd "$(dirname "$0")/.."

password=nucleus-test
names=""
work=$(mktemp -d)
end() {
  for n in $names; do
    docker rm -fv "$n" >/dev/null 2>&1 || true
  done
  names=""
}
trap 'end; rm -r "$work"' EXIT
trap 'exit 130' INT TERM

# start NAME IMAGE [docker run's arguments]
start() {
  name="nucleus-fdw-$1-$$"
  image=$2
  shift 2
  docker image inspect "$image" >/dev/null 2>&1 || docker pull -q "$image" || {
    case $image in */*) path=$image ;; *) path=library/$image ;; esac
    docker pull -q "mirror.gcr.io/$path" && docker tag "mirror.gcr.io/$path" "$image"
  }
  names="$names $name"
  docker run -d --name "$name" "$@" "$image" >/dev/null
}

# ready NAME COMMAND…: until the command succeeds, two minutes at most.
ready() {
  of=$1
  shift
  i=0
  until "$@" >/dev/null 2>&1; do
    i=$((i + 1))
    if [ $i -gt 120 ]; then
      docker logs "$of" 2>&1 | tail -20
      echo "$of did not start in two minutes" >&2
      exit 1
    fi
    sleep 1
  done
}

port() {
  docker port "$1" "$2/tcp" | head -1
}

mysql() {
  servers=""
  for image in ${MYSQL_IMAGES:-mysql:8.4 mariadb:11.4}; do
    start "${image%%:*}" "$image" --tmpfs /var/lib/mysql -p 127.0.0.1::3306 \
      -e MYSQL_ROOT_PASSWORD=$password -e MARIADB_ROOT_PASSWORD=$password
    servers="$servers${servers:+,}$(port "$name" 3306)"
  done
  for n in $names; do
    # (By TCP: while it is being set up it listens on its socket alone.)
    ready "$n" docker exec "$n" sh -c "\$(command -v mysql || command -v mariadb) \
      -h 127.0.0.1 -uroot -p$password -e 'SELECT 1'"
  done
  NUCLEUS_MYSQL=$servers NUCLEUS_MYSQL_PASSWORD=$password \
    cargo test -p nucleus-mysql-fdw --test servers "$@"
}

# A certificate for localhost in $work, and its SHA-256 in $pin.
certificate() {
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=localhost \
    -addext subjectAltName=DNS:localhost \
    -keyout "$work/key.pem" -out "$work/cert.pem" 2>/dev/null
  chmod 755 "$work"
  chmod 644 "$work/key.pem"
  pin=$(openssl x509 -in "$work/cert.pem" -noout -fingerprint -sha256)
  pin=$(echo "${pin#*=}" | tr -d :)
}

clickhouse() {
  certificate
  cat >"$work/tls.xml" <<'XML'
<clickhouse>
  <https_port>8443</https_port>
  <openSSL><server>
    <certificateFile>/tls/cert.pem</certificateFile>
    <privateKeyFile>/tls/key.pem</privateKeyFile>
  </server></openSSL>
</clickhouse>
XML
  start clickhouse "${CLICKHOUSE_IMAGE:-clickhouse/clickhouse-server:25.8}" \
    -p 127.0.0.1::8123 -p 127.0.0.1::8443 -v "$work:/tls:ro" \
    -v "$work/tls.xml:/etc/clickhouse-server/config.d/tls.xml:ro" \
    -e CLICKHOUSE_USER=nucleus -e CLICKHOUSE_PASSWORD=$password
  ready "$name" curl -fsS "http://$(port "$name" 8123)/ping"
  NUCLEUS_CLICKHOUSE=$(port "$name" 8123) NUCLEUS_CLICKHOUSE_PASSWORD=$password \
    NUCLEUS_CLICKHOUSE_TLS=$(port "$name" 8443) \
    NUCLEUS_CLICKHOUSE_PIN=$pin \
    cargo test -p nucleus-clickhouse-fdw --test servers "$@"
}

trino() {
  start trino "${TRINO_IMAGE:-trinodb/trino:484}" -p 127.0.0.1::8080 \
    -e JDK_JAVA_OPTIONS=-Xmx1200m
  ready "$name" sh -c "curl -fsS http://$(port "$name" 8080)/v1/info | grep '\"starting\":false'"
  NUCLEUS_TRINO=$(port "$name" 8080) cargo test -p nucleus-trino-fdw --test servers "$@"
}

sqlserver() {
  if [ "${ACCEPT_EULA:-}" != Y ]; then
    echo "SQL Server's image is under Microsoft's terms: ACCEPT_EULA=Y says you accept them" >&2
    exit 2
  fi
  # (Without one it takes no TLS from the first byte, TDS 8.0; 2022 on
  # Linux takes none with one either.)
  certificate
  cat >"$work/mssql.conf" <<'CONF'
[network]
tlscert = /tls/cert.pem
tlskey = /tls/key.pem
CONF
  registry=mcr.microsoft.com/mssql/server
  for image in ${SQLSERVER_IMAGES:-$registry:2022-latest $registry:2025-latest}; do
    start "sqlserver-${image##*:}" "$image" --platform linux/amd64 -p 127.0.0.1::1433 \
      -v "$work:/tls:ro" -v "$work/mssql.conf:/var/opt/mssql/mssql.conf:ro" \
      -e ACCEPT_EULA=Y -e MSSQL_PID=Developer -e MSSQL_SA_PASSWORD="$password-1A" \
      -e MSSQL_MEMORY_LIMIT_MB=2048
    ready "$name" docker exec "$name" /opt/mssql-tools18/bin/sqlcmd -C -b -S 127.0.0.1 \
      -U sa -P "$password-1A" -Q 'SELECT 1'
    NUCLEUS_SQLSERVER=$(port "$name" 1433) NUCLEUS_SQLSERVER_PASSWORD=$password-1A \
      NUCLEUS_SQLSERVER_PIN=$pin \
      cargo test -p nucleus-sqlserver-fdw --test servers "$@"
    end
  done
}

# library NAME…: the first of these files among the system's libraries.
library() {
  for n in "$@"; do
    for d in /usr/lib/*/odbc /usr/lib64 /usr/lib /opt/homebrew/lib /usr/local/lib; do
      if [ -e "$d/$n" ]; then
        echo "$d/$n"
        return
      fi
    done
  done
  echo "no ODBC driver $1 on this machine" >&2
  return 1
}

odbc() {
  pg=$(library psqlodbcw.so) || exit 1
  lite=$(library libsqlite3odbc.dylib libsqlite3odbc.so) || exit 1
  start postgres "${POSTGRES_IMAGE:-postgres:17}" --tmpfs /var/lib/postgresql/data \
    -p 127.0.0.1::5432 -e POSTGRES_PASSWORD=$password
  ready "$name" docker exec "$name" psql -h 127.0.0.1 -U postgres -c 'SELECT 1'
  at=$(port "$name" 5432)
  NUCLEUS_ODBC="postgres|postgres|$password|DRIVER=$pg;SERVER=127.0.0.1;PORT=${at##*:};DATABASE=postgres
sqlite|x|x|DRIVER=$lite;Database=$work/odbc.sqlite" \
    cargo test -p nucleus-odbc "$@"
}

systems=""
while [ $# -gt 0 ]; do
  case $1 in
    mysql | clickhouse | trino | sqlserver | odbc) systems="$systems $1" ;;
    --) shift && break ;;
    *)
      echo "usage: scripts/foreign-test.sh [mysql] [clickhouse] [trino] [sqlserver] [odbc] [-- arguments]" >&2
      exit 2
      ;;
  esac
  shift
done
for system in ${systems:-mysql clickhouse trino}; do
  echo "== $system"
  $system "$@"
  end
done
