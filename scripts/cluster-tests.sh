#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# The drivers against a cluster (PLAN.md §M17.5 R5): for each language a
# primary and two replicas of their own (`--cluster`, lease 1 s), the
# primary named first in NUCLEUS_CLUSTER, its process in
# NUCLEUS_CLUSTER_PRIMARY_PID — the test kills it and checks that its
# connection finds the new primary — and each server's in
# NUCLEUS_CLUSTER_PIDS (the same order): the last replica killed, the new
# primary loses its lease.
#
#   scripts/cluster-tests.sh <path-to-nucleus-binary> [c|cpp|java|python|js ...]
set -euo pipefail
bin=$(cd "$(dirname "${1:?usage: scripts/cluster-tests.sh <nucleus binary> [langs]}")" && pwd)/$(basename "$1")
shift
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
pids=()
stop() {
  [ ${#pids[@]} -gt 0 ] && kill "${pids[@]}" 2>/dev/null || true
  [ ${#pids[@]} -gt 0 ] && wait "${pids[@]}" 2>/dev/null || true
  pids=()
}
trap 'stop; rm -r "$work"' EXIT

free_ports() {
  python3 -c 'import socket
s=[socket.socket() for _ in range(3)]
[x.bind(("127.0.0.1",0)) for x in s]
print(" ".join(str(x.getsockname()[1]) for x in s))'
}

# A fresh cluster in $work/$1: exports NUCLEUS_CLUSTER and the pids.
cluster() {
  local d=$work/$1 ports names i others
  NUCLEUS_CLUSTER_PIDS=""
  read -r -a ports <<<"$(free_ports)"
  names=(p r1 r2)
  for i in 0 1 2; do
    others=""
    for j in 0 1 2; do
      [ "$j" = "$i" ] || others="$others${others:+,}${names[$j]}@127.0.0.1:${ports[$j]}"
    done
    local args=("$d/${names[$i]}" --listen "127.0.0.1:${ports[$i]}" --replication
      --cluster "$others" --member "${names[$i]}" --lease 1000)
    [ "$i" = 0 ] || args+=(--replica-of "127.0.0.1:${ports[0]}" --replica-slot "${names[$i]}")
    "$bin" server "${args[@]}" 2>"$d-${names[$i]}.log" &
    pids+=($!)
    [ "$i" = 0 ] && export NUCLEUS_CLUSTER_PRIMARY_PID=$!
    NUCLEUS_CLUSTER_PIDS="$NUCLEUS_CLUSTER_PIDS${NUCLEUS_CLUSTER_PIDS:+,}$!"
  done
  export NUCLEUS_CLUSTER_PIDS
  export NUCLEUS_CLUSTER="127.0.0.1:${ports[0]},127.0.0.1:${ports[1]},127.0.0.1:${ports[2]}"
  # Ready: both replicas following the leased primary.
  for _ in $(seq 200); do
    if "$bin" sql -h "127.0.0.1:${ports[1]}" -c "SELECT 1 FROM nc_catalog.replication WHERE role = 'replica' AND connected" 2>/dev/null | grep -q "1 row" &&
      "$bin" sql -h "127.0.0.1:${ports[2]}" -c "SELECT 1 FROM nc_catalog.replication WHERE role = 'replica' AND connected" 2>/dev/null | grep -q "1 row"; then
      echo "cluster on $NUCLEUS_CLUSTER"
      return 0
    fi
    sleep 0.1
  done
  tail -5 "$d"-*.log
  echo "the cluster did not start"
  exit 1
}

have() { command -v "$1" >/dev/null; }
langs=("$@")
if [ ${#langs[@]} -eq 0 ]; then
  have cc && langs+=(c)
  have javac && langs+=(java)
  have python3 && langs+=(python)
  have node && langs+=(js)
  have go && langs+=(go)
  have dotnet && langs+=(dotnet)
fi

for lang in "${langs[@]}"; do
  echo "== $lang"
  cluster "$lang"
  case $lang in
    c)
      make -s -C "$root/drivers/c" OUT="$work/c-build" test
      "$work/c-build/test_nucleus" ;;
    java)
      javac -Xlint:all -Werror -d "$work/java" $(find "$root/drivers/java/src" -name '*.java')
      java -cp "$work/java" org.nucleusdb.NucleusTest ;;
    python)
      python3 "$root/drivers/python/tests/test_nucleus.py" -v Cluster ;;
    js)
      node --test --test-force-exit --test-name-pattern="a failover" "$root/drivers/js/test/nucleus.test.ts" ;;
    go)
      (cd "$root/drivers/go" && go test -count=1 -timeout 180s -run Failover ./...) ;;
    dotnet)
      dotnet run -f net10.0 --artifacts-path "$work/dotnet" --project "$root/drivers/dotnet/test/Nucleus.Data.Tests" -- A_failover ;;
    *)
      echo "unknown: $lang"; exit 1 ;;
  esac
  stop
done
