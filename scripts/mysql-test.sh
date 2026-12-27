#!/bin/sh
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# The mysql connector's tests against real servers: MySQL and MariaDB in
# Docker, on free ports of this machine, removed at the end.
#
#   scripts/mysql-test.sh [cargo test's arguments]
set -eu
cd "$(dirname "$0")/.."

password=nucleus-test
names=""
end() {
  for n in $names; do
    docker rm -fv "$n" >/dev/null 2>&1 || true
  done
}
trap end EXIT
trap 'exit 130' INT TERM

servers=""
for image in ${MYSQL_IMAGES:-mysql:8.4 mariadb:11.4}; do
  name="nucleus-fdw-$(echo "$image" | tr ':/' '--')-$$"
  docker image inspect "$image" >/dev/null 2>&1 || docker pull -q "$image" ||
    { docker pull -q "mirror.gcr.io/library/$image" &&
      docker tag "mirror.gcr.io/library/$image" "$image"; }
  names="$names $name"
  docker run -d --name "$name" --tmpfs /var/lib/mysql -p 127.0.0.1::3306 \
    -e MYSQL_ROOT_PASSWORD=$password -e MARIADB_ROOT_PASSWORD=$password "$image" >/dev/null
  servers="$servers${servers:+,}$(docker port "$name" 3306/tcp | head -1)"
done
for name in $names; do
  i=0
  # (By TCP: while it is being set up it listens on its socket alone.)
  until docker exec "$name" sh -c "\$(command -v mysql || command -v mariadb) \
      -h 127.0.0.1 -uroot -p$password -e 'SELECT 1'" >/dev/null 2>&1; do
    i=$((i + 1))
    if [ $i -gt 120 ]; then
      docker logs "$name" 2>&1 | tail -20
      echo "$name did not start in two minutes" >&2
      exit 1
    fi
    sleep 1
  done
done
echo "servers: $servers"
NUCLEUS_MYSQL=$servers NUCLEUS_MYSQL_PASSWORD=$password \
  cargo test -p nucleus-mysql-fdw --test servers "$@"
