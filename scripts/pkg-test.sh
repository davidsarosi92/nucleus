#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# The macOS installer end to end (PLAN.md §M28 D5), as `sudo installer`
# runs it:
#
#   1. its payload: no ._ files (extended attributes left behind);
#   2. installed: the programs in /usr/local/bin, the service running on
#      20035, its first password in the file only administrators read;
#   3. installed again over it (an upgrade in place): a table kept;
#   4. removed by uninstall.sh: the service and the programs gone, the
#      data kept;
#   5. installed with the service unticked: the programs, no service;
#   6. installed with /etc/nucleus/service-options (a port, a directory,
#      a password), then removed with its data.
#
# Changes the machine: for CI's macOS runner (passwordless sudo).
#
#   scripts/pkg-test.sh <nucleus-<version>-macos-<arch>.pkg>
set -euo pipefail

pkg=${1:?usage: scripts/pkg-test.sh <.pkg>}
work=$(mktemp -d)
first="SELECT 'installed' AS x"
bin=/usr/local/bin/nucleus

query() { # <port> <password> <sql> <expected>
  local out=
  for _ in $(seq 120); do
    if out=$("$bin" sql -h "127.0.0.1:$1" -U admin --password "$2" -c "$3" 2>&1) && grep -q "$4" <<<"$out"; then
      return 0
    fi
    sleep 0.5
  done
  echo "pkg-test: no answer to $3 on port $1: $out" >&2
  sudo tail -40 /usr/local/var/nucleus/nucleus.log >&2 || true
  sudo tail -40 /var/log/install.log >&2 || true
  return 1
}
install_pkg() { sudo installer -pkg "$pkg" -target / "$@"; }
status() { local c=0; "$bin" service status >/dev/null 2>&1 || c=$?; echo "$c"; }

echo "== 1. the payload"
if pkgutil --payload-files "$pkg" | grep -q '/\._'; then
  echo "pkg-test: ._ files in the payload:" >&2
  pkgutil --payload-files "$pkg" | grep '/\._' >&2
  exit 1
fi

echo "== 2. installed"
install_pkg
[ -x /usr/local/bin/ncsql ] || { echo "pkg-test: no ncsql" >&2; exit 1; }
[ -f /usr/local/share/nucleus/COPYRIGHT ] || { echo "pkg-test: no notices" >&2; exit 1; }
[ "$(status)" = 0 ] || { echo "pkg-test: the service is not running" >&2; "$bin" service status || true; exit 1; }
pw=$(sudo sed -n 's/^password = //p' /etc/nucleus/nucleus.initial-password)
[ -n "$pw" ] || { echo "pkg-test: no first password written" >&2; exit 1; }
query 20035 "$pw" "$first" installed

echo "== 3. installed again: an upgrade in place"
query 20035 "$pw" "CREATE TABLE kept (x INT)" ""
query 20035 "$pw" "INSERT INTO kept VALUES (42)" ""
install_pkg
[ "$(status)" = 0 ] || { echo "pkg-test: not running after the upgrade" >&2; exit 1; }
query 20035 "$pw" "SELECT x FROM kept" 42

echo "== 4. removed, the data kept"
sudo /usr/local/share/nucleus/uninstall.sh
[ ! -e "$bin" ] || { echo "pkg-test: the program is still there" >&2; exit 1; }
[ ! -e /Library/LaunchDaemons/org.nucleus.nucleus.plist ] || { echo "pkg-test: the service is still there" >&2; exit 1; }
sudo test -d /usr/local/var/nucleus/data || { echo "pkg-test: the data was removed" >&2; exit 1; }
if pkgutil --pkg-info org.nucleus.programs >/dev/null 2>&1; then echo "pkg-test: the receipt is still there" >&2; exit 1; fi

echo "== 5. the service unticked"
cat > "$work/choices.xml" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<array>
  <dict>
    <key>choiceIdentifier</key><string>service</string>
    <key>choiceAttribute</key><string>selected</string>
    <key>attributeSetting</key><integer>0</integer>
  </dict>
</array>
</plist>
EOF
install_pkg -applyChoiceChangesXML "$work/choices.xml"
[ -x "$bin" ] || { echo "pkg-test: no program" >&2; exit 1; }
[ "$(status)" = 4 ] || { echo "pkg-test: a service installed, unticked" >&2; "$bin" service status || true; exit 1; }

echo "== 6. installed with /etc/nucleus/service-options"
# (A directory the service's account reaches: not a user's temporary one.)
custom=/usr/local/var/nucleus-pkg-test
sudo sh -c "echo '--port 20135 --password pkg-pass --dir $custom' > /etc/nucleus/service-options"
install_pkg
query 20135 pkg-pass "$first" installed
sudo test -d "$custom/data" || { echo "pkg-test: not in the directory given" >&2; exit 1; }
sudo /usr/local/share/nucleus/uninstall.sh --dir "$custom" --remove-data
for d in "$custom" /usr/local/var/nucleus /etc/nucleus; do
  if sudo test -e "$d"; then sudo rm -r "$d"; fi
done
rm -r "$work"
echo "pkg-test: all passed"
