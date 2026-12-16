#!/bin/sh
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# Removes what the macOS installer installed (PLAN.md §M28 D5): the
# service (its settings and data kept, unless --remove-data), the
# programs, this directory and the installer's receipts.
#
#   sudo /usr/local/share/nucleus/uninstall.sh [--remove-data]
set -eu
[ "$(id -u)" = 0 ] || { echo "uninstall.sh: run it with sudo" >&2; exit 1; }
if [ -x /usr/local/bin/nucleus ]; then
  /usr/local/bin/nucleus service uninstall "$@"
fi
rm -f /usr/local/bin/nucleus /usr/local/bin/ncsql
rm -r /usr/local/share/nucleus
pkgutil --forget org.nucleus.programs >/dev/null 2>&1 || true
pkgutil --forget org.nucleus.service >/dev/null 2>&1 || true
echo "nucleus removed"
