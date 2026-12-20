#!/bin/sh
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# nucleus on a DigitalOcean Droplet (PLAN.md §M28 D5; docs/digitalocean.md):
# pasted into "Advanced options → Add initialized data" (user data) when the
# Droplet is made, cloud-init runs it once, as root, at the first boot.  It
#
#   1. mounts a Block Storage volume (when one is named) at /var/lib/nucleus,
#      the service's home: formatted only when it has no filesystem yet, so
#      a volume moved from another Droplet keeps its database;
#   2. installs nucleus from the signed apt or dnf repository (Ubuntu,
#      Debian; Rocky, AlmaLinux, Fedora, CentOS Stream);
#   3. makes it the Droplet's service (`nucleus service install`), listening
#      on the Droplet's VPC address by default: the other Droplets of the
#      VPC reach it, the internet does not;
#   4. opens the port in ufw or firewalld when one of them is running.
#
# The first administrator is `admin`, its random password in
# /etc/nucleus/nucleus.initial-password (root's alone): a password written
# here would be readable by every program on the Droplet, from the
# metadata service.  Run by hand again (sudo sh user-data.sh) it changes
# what its settings say and keeps the data.  Its output: cloud-init's log,
# /var/log/cloud-init-output.log.

# --- Settings: edit these lines before pasting. ---------------------------

# The Block Storage volume attached to the Droplet, by its name ("": the
# data on the Droplet's own disk).  "Manually Format & Mount" when the
# volume is made: this script formats and mounts it.
NUCLEUS_VOLUME=${NUCLEUS_VOLUME-}
# Where the server listens: vpc (the Droplet's VPC address), local
# (127.0.0.1: this Droplet only), public (0.0.0.0: every network — with a
# Cloud Firewall in front), or an address.
NUCLEUS_ADDRESS=${NUCLEUS_ADDRESS:-vpc}
NUCLEUS_PORT=${NUCLEUS_PORT:-20035}
# A version (0.3.0) instead of the newest; more `nucleus service install`
# options (--pg-compat is a server option: see docs/digitalocean.md).
NUCLEUS_VERSION=${NUCLEUS_VERSION-}
NUCLEUS_OPTIONS=${NUCLEUS_OPTIONS-}

# --- (Tests change these.) ----------------------------------------------------
NUCLEUS_REPO_URL=${NUCLEUS_REPO_URL:-https://davidsarosi92.github.io/nucleus-packages}
NUCLEUS_METADATA_URL=${NUCLEUS_METADATA_URL:-http://169.254.169.254/metadata/v1}
NUCLEUS_VOLUME_DEVICE=${NUCLEUS_VOLUME_DEVICE:-/dev/disk/by-id/scsi-0DO_Volume_$NUCLEUS_VOLUME}

set -eu
home=/var/lib/nucleus
say() { printf 'nucleus: %s\n' "$*" >&2; }
fail() { say "$*"; exit 1; }
[ "$(id -u)" = 0 ] || fail "run as root (cloud-init does; by hand: sudo sh $0)"
fetch() { curl -fsSL --retry 5 --retry-delay 2 --max-time 60 "$@"; }

# 1. The volume.
if [ -n "$NUCLEUS_VOLUME" ]; then
  dev=$NUCLEUS_VOLUME_DEVICE
  i=0
  while [ ! -b "$dev" ]; do
    i=$((i + 1))
    [ "$i" -le 60 ] || fail "no volume at $dev: is $NUCLEUS_VOLUME attached to this Droplet?"
    sleep 1
  done
  dev=$(readlink -f "$dev")
  fs=$(blkid -o value -s TYPE "$dev" || true)
  if [ -z "$fs" ]; then
    say "formatting $dev (ext4)"
    mkfs.ext4 -q "$dev"
    fs=ext4
  else
    say "$dev has a filesystem ($fs) already: kept"
  fi
  # "Automatically Format & Mount" mounted it under /mnt and wrote its line
  # in /etc/fstab: unmounted, the line commented out.
  for m in $(findmnt -rn -S "$dev" -o TARGET || true); do
    [ "$m" = "$home" ] && continue
    say "unmounting $dev from $m"
    umount "$m"
    sed -i "\\#^[^#]*[[:space:]]${m}[[:space:]]#s|^|# (nucleus: mounted at $home instead) |" /etc/fstab
  done
  uuid=$(blkid -o value -s UUID "$dev")
  mkdir -p "$home"
  if ! grep -q "^UUID=${uuid}[[:space:]]" /etc/fstab; then
    printf 'UUID=%s %s %s defaults,nofail,noatime,discard 0 2\n' "$uuid" "$home" "$fs" >>/etc/fstab
  fi
  findmnt -rn "$home" >/dev/null || mount "$home"
  # The server only with its volume: not started on the empty directory
  # beneath it when the volume is missing at a boot.
  mkdir -p /etc/systemd/system/nucleus.service.d
  printf '[Unit]\nRequiresMountsFor=%s\n' "$home" >/etc/systemd/system/nucleus.service.d/volume.conf
  systemctl daemon-reload
fi

# 2. The address.
case $NUCLEUS_ADDRESS in
  vpc)
    addr=$(fetch "$NUCLEUS_METADATA_URL/interfaces/private/0/ipv4/address" || true)
    [ -n "$addr" ] || fail "the Droplet has no VPC address (the metadata service named none): NUCLEUS_ADDRESS=local or public"
    ;;
  local) addr=127.0.0.1 ;;
  public) addr=0.0.0.0 ;;
  *) addr=$NUCLEUS_ADDRESS ;;
esac

# 3. The package, from the repository; the service installed below, by
# this script (its errors fail it), not by the package's script.
if command -v apt-get >/dev/null 2>&1; then
  export DEBIAN_FRONTEND=noninteractive
  install -d -m 755 /etc/apt/keyrings
  fetch -o /etc/apt/keyrings/nucleus.asc "$NUCLEUS_REPO_URL/nucleus.asc"
  fetch -o /etc/apt/sources.list.d/nucleus.sources "$NUCLEUS_REPO_URL/nucleus.sources"
  # Debian 14 and Ubuntu 26.04 have a package of the same name (a periodic
  # table, a higher version): the pin keeps apt to this repository's (its
  # Release's Origin; the repository's nucleus.pref, written here).
  printf 'Package: nucleus\nPin: release o=nucleus\nPin-Priority: 1001\n' >/etc/apt/preferences.d/nucleus.pref
  apt-get update -q
  NUCLEUS_SERVICE=no apt-get install -y -q "nucleus${NUCLEUS_VERSION:+=$NUCLEUS_VERSION}"
elif command -v dnf >/dev/null 2>&1; then
  fetch -o /etc/yum.repos.d/nucleus.repo "$NUCLEUS_REPO_URL/nucleus.repo"
  NUCLEUS_SERVICE=no dnf install -y -q "nucleus${NUCLEUS_VERSION:+-$NUCLEUS_VERSION}"
else
  fail "neither apt-get nor dnf here: an Ubuntu, Debian, Rocky, AlmaLinux, Fedora or CentOS Stream image"
fi
nucleus --version 2>/dev/null | grep -q '^protocol ' ||
  fail "the nucleus installed is not the database (another package of that name?)"
# SELinux (Rocky, AlmaLinux, …): the volume's files labelled as the
# policy nucleus-selinux just loaded says, before the server writes there.
if [ -n "$NUCLEUS_VOLUME" ] && command -v restorecon >/dev/null 2>&1; then
  restorecon -R "$home"
fi
# shellcheck disable=SC2086 # NUCLEUS_OPTIONS: several options
nucleus service install --listen "$addr:$NUCLEUS_PORT" $NUCLEUS_OPTIONS

# 4. The firewall of the Droplet, when one runs.
if command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep -q '^Status: active'; then
  case $addr in
    127.*) ;;
    0.0.0.0) ufw allow "$NUCLEUS_PORT/tcp" ;;
    *)
      iface=$(ip -o -4 addr show | awk -v a="$addr" '{ split($4, p, "/") } p[1] == a { print $2; exit }')
      if [ -n "$iface" ]; then
        ufw allow in on "$iface" to any port "$NUCLEUS_PORT" proto tcp
      else
        ufw allow "$NUCLEUS_PORT/tcp"
      fi ;;
  esac
elif command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
  case $addr in
    127.*) ;;
    *) firewall-cmd -q --permanent --add-port="$NUCLEUS_PORT/tcp" && firewall-cmd -q --reload ;;
  esac
fi

say "nucleus $(nucleus --version | sed -n '1s/^nucleus //p') listens on $addr:$NUCLEUS_PORT${NUCLEUS_VOLUME:+, its data on the volume $NUCLEUS_VOLUME}"
if [ -f /etc/nucleus/nucleus.initial-password ]; then
  say "admin's first password: sudo cat /etc/nucleus/nucleus.initial-password"
fi
