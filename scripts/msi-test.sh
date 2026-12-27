#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# The Windows installer end to end (PLAN.md §M28 D5), as an administrator
# would run it silently:
#
#   1. installed with the defaults: the service running on 20035, its
#      first password in the file only administrators read, the programs
#      on the system PATH;
#   2. a table written, then the next version installed over it (a major
#      upgrade, built here from the same files): the service upgraded in
#      place, the table there, the password unchanged;
#   3. removed: the service, the programs and the PATH entry gone, the
#      settings and the data kept;
#   4. installed with the dialog's settings as properties (a port, a data
#      directory, a password, started when asked), then removed with its
#      data.
#
# Changes the machine: for CI's Windows runner (an administrator).
#
#   scripts/msi-test.sh <nucleus-<version>-windows-x86_64.msi> <the .zip beside it>
set -euo pipefail

msi=${1:?usage: scripts/msi-test.sh <.msi> <.zip>}
zip=${2:?usage: scripts/msi-test.sh <.msi> <.zip>}
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
first="SELECT 'installed' AS x"

ps() { powershell.exe -NoProfile -Command "$1" | tr -d '\r'; }
pf=$(cygpath -u "$(ps '$env:ProgramFiles')")
pd=$(cygpath -u "$(ps '$env:ProgramData')")
bin="$pf/nucleus/bin/nucleus.exe"

# msiexec, waited for (ten minutes at most), its log kept (and shown when
# it fails).
msiexec_() { # <log name> <msiexec arguments…>
  local name=$1; shift
  local log list="" a code
  log=$(cygpath -w "$work/$name.log")
  # A PowerShell array of the arguments ('' for a quote; one with a space
  # in double quotes, as msiexec reads it: a property's value alone,
  # NAME="a b" — "NAME=a b" it answers with a window of its usage, /qn or
  # not, and waits for a click).
  for a in "$@" /qn '/l*v' "$log"; do
    case $a in
      [A-Z]*=*" "*) a="${a%%=*}=\"${a#*=}\"" ;;
      *" "*) a="\"$a\"" ;;
    esac
    list="$list,'${a//\'/\'\'}'"
  done
  code=$(ps "\$p = Start-Process msiexec.exe -ArgumentList @(${list#,}) -PassThru; \$null = \$p.Handle
    if (\$p.WaitForExit(600000)) { \$p.ExitCode } else { \$p.Kill(); 'no code: not done in ten minutes' }")
  if [ "$code" != 0 ]; then
    echo "msi-test: msiexec $* exited $code" >&2
    { iconv -f UTF-16LE -t UTF-8 "$work/$name.log" 2>/dev/null || cat "$work/$name.log"; } |
      grep -iE "error|failed|return value 3|WixQuietExec|nucleus" | tail -60 >&2 || true
    exit 1
  fi
}

query() { # <port> <password> <sql> <expected>
  local out=
  for _ in $(seq 120); do
    if out=$("$bin" sql -h "127.0.0.1:$1" -U admin --password "$2" -c "$3" 2>&1) && grep -q "$4" <<<"$out"; then
      return 0
    fi
    sleep 0.5
  done
  echo "msi-test: no answer to $3 on port $1: $out" >&2
  tail -40 "$pd/nucleus/nucleus/nucleus.log" 2>/dev/null >&2 || true
  return 1
}

system_path() { ps '[Environment]::GetEnvironmentVariable("Path","Machine")'; }

# The program `nucleus service install` copied there before (an earlier
# test): not the installer's, so gone first.
if [ -e "$pf/nucleus" ]; then rm -r "$pf/nucleus"; fi

echo "== 1. installed with the defaults"
msiexec_ install /i "$(cygpath -w "$msi")"
"$bin" service status
pw=$(sed -n 's/^password = //p' "$pd/nucleus/nucleus.initial-password" | tr -d '\r')
[ -n "$pw" ] || { echo "msi-test: no first password written" >&2; exit 1; }
query 20035 "$pw" "$first" installed
system_path | grep -qi 'nucleus\\bin' || { echo "msi-test: not on the system PATH" >&2; exit 1; }
for f in LICENSE COPYRIGHT THIRD_PARTY.md THIRD_PARTY_CRATES.md; do
  [ -f "$pf/nucleus/$f" ] || { echo "msi-test: $f not installed" >&2; exit 1; }
done
menu="$pd/Microsoft/Windows/Start Menu/Programs/Nucleus"
for f in "Nucleus command prompt.lnk" "Uninstall Nucleus.lnk"; do
  [ -f "$menu/$f" ] || { echo "msi-test: no Start menu entry $f" >&2; ls "$menu" >&2 || true; exit 1; }
done
ps '(Get-Service nucleus).DisplayName' | grep -qx 'Nucleus database server' ||
  { echo "msi-test: the service is not shown as Nucleus database server" >&2; ps '(Get-Service nucleus).DisplayName' >&2; exit 1; }

echo "== 2. the next version over it"
query 20035 "$pw" "CREATE TABLE kept (x INT)" ""
query 20035 "$pw" "INSERT INTO kept VALUES (42)" ""
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
version=${version%%-*}
next="${version%.*}.$(( ${version##*.} + 1 ))"
mkdir -p "$work/stage"
powershell.exe -NoProfile -Command "Expand-Archive -Path '$(cygpath -w "$zip")' -DestinationPath '$(cygpath -w "$work/stage")'"
stage=$(ls -d "$work/stage"/nucleus-*)
wix build -arch x64 -pdbtype none -ext WixToolset.UI.wixext -ext WixToolset.Util.wixext \
  -d "Version=$next" -d "Stage=$(cygpath -w "$stage")" \
  "$(cygpath -w "$root/packaging/windows/nucleus.wxs")" -o "$(cygpath -w "$work/next.msi")"
msiexec_ upgrade /i "$(cygpath -w "$work/next.msi")"
"$bin" service status
query 20035 "$pw" "SELECT x FROM kept" 42
[ "$(ps '(Get-ItemProperty HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\* | Where-Object DisplayName -ceq Nucleus | Measure-Object).Count')" = 1 ] ||
  { echo "msi-test: not one Nucleus in Programs and Features after the upgrade" >&2; exit 1; }

echo "== 3. removed, the data kept"
msiexec_ remove /x "$(cygpath -w "$work/next.msi")"
if sc.exe query nucleus >/dev/null 2>&1; then
  echo "msi-test: the service is still there" >&2; exit 1
fi
[ ! -e "$bin" ] || { echo "msi-test: the program is still there" >&2; exit 1; }
if system_path | grep -qi 'nucleus\\bin'; then echo "msi-test: still on the system PATH" >&2; exit 1; fi
[ ! -e "$menu" ] || { echo "msi-test: the Start menu folder is still there" >&2; exit 1; }
[ -d "$pd/nucleus/nucleus/data" ] || { echo "msi-test: the data was removed" >&2; exit 1; }
[ -f "$pd/nucleus/nucleus.conf" ] || { echo "msi-test: the settings were removed" >&2; exit 1; }

echo "== 4. installed with the dialog's settings"
dir="$(cygpath -w "$work/custom")\\"
msiexec_ custom /i "$(cygpath -w "$msi")" PORT=20135 ADDRESS=127.0.0.1 "DATADIR=$dir" ADMINPASSWORD=msi-pass STARTMODE=manual \
  "SUPERUSERFROM=local, 10.0.5.0/24"
# Started when asked: not now, not at boot.
sc.exe qc nucleus | grep -q DEMAND_START || { echo "msi-test: not started when asked" >&2; sc.exe qc nucleus; exit 1; }
sc.exe start nucleus >/dev/null
query 20135 msi-pass "$first" installed
NCPASSWORD=msi-pass "$bin" sql -h 127.0.0.1:20135 -U admin \
  -c "SELECT value FROM nc_catalog.database_settings WHERE name = 'superuser_from'" |
  grep -q '10\.0\.5\.0/24' || { echo "msi-test: SUPERUSERFROM was not set" >&2; exit 1; }
[ -d "$work/custom/data" ] || { echo "msi-test: not in the data directory given" >&2; exit 1; }
msiexec_ remove2 /x "$(cygpath -w "$msi")"
rm -r "$work/custom" "$pd/nucleus"
rm -r "$work"
echo "msi-test: all passed"
