#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# nucleus as this machine's service, end to end (PLAN.md §M14.35 SV6):
# installed (from the .deb on Linux, by `nucleus service install`
# elsewhere), its first query with the password made at install, killed
# and restarted by the service manager, upgraded in place with its data,
# stopped cleanly, a second instance on the default port given the next
# free one, a port given and taken refused (exit 78, nothing changed),
# removed.  Changes the machine: for CI's runners (root or an
# administrator, passwordless sudo).
#
#   scripts/service-test.sh <nucleus binary> [<.deb>]
set -euo pipefail

# `cli` asks (the same version, wherever it is); `bin` is the one the
# service runs (the .deb's /usr/bin/nucleus, gone with the package).
cli=${1:?usage: scripts/service-test.sh <nucleus binary> [<.deb>]}
bin=$cli
deb=${2:-}
first="SELECT 'installed' AS x"

case "$(uname -s)" in
  Linux)  os=linux ;;
  Darwin) os=macos ;;
  MINGW*|MSYS*|CYGWIN*) os=windows ;;
  *) echo "service-test: no service manager known on $(uname -s)" >&2; exit 1 ;;
esac

# Root's commands: sudo where there is one (Windows's runner is an
# administrator already).
as_root() { if [ "$os" = windows ]; then "$@"; else sudo "$@"; fi; }

case $os in
  windows) conf_dir="$(cygpath -u "$(powershell.exe -NoProfile -Command '$env:ProgramData' | tr -d '\r')")/nucleus" ;;
  *)       conf_dir=/etc/nucleus ;;
esac
password() { as_root cat "$conf_dir/$1.initial-password" | sed -n 's/^password = //p' | tr -d '\r'; }

# The service's process id, as its manager has it (empty: not running).
service_pid() {
  case $os in
    linux)   systemctl show -p MainPID --value "$1" | grep -v '^0$' || true ;;
    macos)   sudo launchctl print "system/org.nucleus.$1" 2>/dev/null | awk '$1 == "pid" {print $3}' ;;
    windows) sc.exe queryex "$1" | awk '$1 == "PID" {print $3}' | grep -v '^0$' || true ;;
  esac
}

# The query answered within a minute, as the service's administrator.
query() { # <port> <user> <password> <sql> <expected>
  for _ in $(seq 120); do
    if out=$("$cli" sql -h "127.0.0.1:$1" -U "$2" --password "$3" -c "$4" 2>&1) && grep -q "$5" <<<"$out"; then
      return 0
    fi
    sleep 0.5
  done
  echo "service-test: no answer to $4 on port $1: $out" >&2
  logs nucleus
  return 1
}

logs() {
  case $os in
    linux)   sudo journalctl -u "$1" --no-pager -n 40 || true ;;
    macos)   sudo tail -40 "/usr/local/var/$1/nucleus.log" || true ;;
    windows) tail -40 "$conf_dir/$1/nucleus.log" || true ;;
  esac
}

echo "== installed"
if [ -n "$deb" ]; then
  sudo dpkg -i "$deb"
  bin=/usr/bin/nucleus
else
  as_root "$bin" service install
fi
pw=$(password nucleus)
[ -n "$pw" ] || { echo "service-test: no first password written" >&2; exit 1; }
query 20035 admin "$pw" "$first" installed
"$cli" service status

echo "== killed: restarted by the service manager"
query 20035 admin "$pw" "CREATE TABLE kept (x int PRIMARY KEY); INSERT INTO kept VALUES (42)" INSERT
pid=$(service_pid nucleus)
[ -n "$pid" ] || { echo "service-test: no process for the service" >&2; exit 1; }
case $os in
  windows) taskkill.exe //F //PID "$pid" ;;
  *)       sudo kill -9 "$pid" ;;
esac
for _ in $(seq 120); do
  now=$(service_pid nucleus)
  [ -n "$now" ] && [ "$now" != "$pid" ] && break
  sleep 0.5
done
[ -n "$now" ] && [ "$now" != "$pid" ] || { echo "service-test: not restarted after a kill" >&2; logs nucleus; exit 1; }
query 20035 admin "$pw" "SELECT x FROM kept" 42

echo "== upgraded in place: its data and its logins kept"
if [ -n "$deb" ]; then sudo dpkg -i "$deb"; else as_root "$bin" service install; fi
query 20035 admin "$pw" "SELECT x FROM kept" 42

echo "== its address changed in place: its own port no conflict (gh #52)"
out=$(as_root "$bin" service install --address 0.0.0.0 2>&1) || { echo "$out"; exit 1; }
grep -q "listening on 0.0.0.0:20035" <<<"$out" || { echo "$out"; echo "service-test: not on 0.0.0.0:20035" >&2; exit 1; }
query 20035 admin "$pw" "SELECT x FROM kept" 42
out=$(as_root "$bin" service install --address 127.0.0.1 2>&1) || { echo "$out"; exit 1; }
grep -q "listening on 127.0.0.1:20035" <<<"$out" || { echo "$out"; echo "service-test: not back on 127.0.0.1:20035" >&2; exit 1; }
query 20035 admin "$pw" "SELECT x FROM kept" 42

echo "== a second instance: the default port taken, the next free one"
out=$(as_root "$bin" service install --instance two 2>&1) || { echo "$out"; exit 1; }
echo "$out"
grep -q "is taken" <<<"$out"
port=$(sed -n 's/^  listening on 127.0.0.1:\([0-9]*\)$/\1/p' <<<"$out")
[ -n "$port" ] && [ "$port" != 20035 ]
query "$port" admin "$(password nucleus-two)" "$first" installed

echo "== a port given and taken: refused, nothing changed"
set +e
out=$(as_root "$bin" service install --instance three --listen 127.0.0.1:20035 2>&1)
code=$?
set -e
echo "$out"
[ "$code" = 78 ] || { echo "service-test: exit $code, not 78" >&2; exit 1; }
grep -q "the next free port" <<<"$out"
if "$cli" service status --instance three; then echo "service-test: three was installed" >&2; exit 1; fi

echo "== stopped cleanly: a checkpoint, nothing to replay"
# The service's log, as its manager keeps it.
service_log() {
  case $os in
    linux)   sudo journalctl -u nucleus --no-pager -o cat ;;
    macos)   sudo cat /usr/local/var/nucleus/nucleus.log ;;
    windows) cat "$conf_dir/nucleus/nucleus.log" ;;
  esac
}
checkpoints=$(service_log | grep -c "checkpoint taken" || true)
case $os in
  linux)   sudo systemctl stop nucleus ;;
  macos)   sudo launchctl kill TERM system/org.nucleus.nucleus ;;
  windows) sc.exe stop nucleus >/dev/null ;;
esac
# Stopped (its manager answers before it is): a checkpoint more, no process.
for _ in $(seq 120); do
  [ -z "$(service_pid nucleus)" ] && [ "$(service_log | grep -c "checkpoint taken" || true)" -gt "$checkpoints" ] && break
  sleep 0.5
done
if [ -n "$(service_pid nucleus)" ]; then echo "service-test: not stopped" >&2; exit 1; fi
[ "$(service_log | grep -c "checkpoint taken" || true)" -gt "$checkpoints" ]
lines=$(service_log | wc -l)
case $os in
  linux)   sudo systemctl start nucleus || { sudo systemctl status nucleus --no-pager || true; logs nucleus; exit 1; } ;;
  # Ended cleanly (0): launchd leaves it stopped until asked.
  macos)   sudo launchctl kickstart system/org.nucleus.nucleus ;;
  windows) sc.exe start nucleus >/dev/null ;;
esac
query 20035 admin "$pw" "SELECT x FROM kept" 42
if service_log | tail -n +$((lines + 1)) | grep "recovered:"; then
  echo "service-test: the WAL replayed after a clean stop" >&2; exit 1
fi

echo "== removed"
as_root "$bin" service uninstall --instance two --remove-data
if [ -n "$deb" ]; then
  sudo dpkg -r nucleus
else
  as_root "$bin" service uninstall --remove-data
fi
if "$cli" service status >/dev/null 2>&1; then echo "service-test: still installed" >&2; exit 1; fi
sleep 1
if "$cli" sql -h 127.0.0.1:20035 -c "SELECT 1" >/dev/null 2>&1; then
  echo "service-test: something still listens on 20035" >&2; exit 1
fi
echo "service-test: ok"
