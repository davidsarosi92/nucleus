#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# The .rpm on Red Hat Enterprise Linux's userland and Fedora's (PLAN.md §M28
# D5, gh #52): in each image given — Red Hat's Universal Base Images 8, 9
# and 10 by default (free, no subscription), fedora:latest — the package
# installed by dnf from the file, as a user would, and its first query.
# Then, where the dist directory has it, the SELinux policy's package
# (nucleus-selinux, scripts/selinux-policy.sh): installed over the
# targeted policy, its neverallow rules asserted while the module is
# linked in (expand-check), the module, the port type of 20035-20040 and
# the files' labels checked in the policy store, then removed (the
# module, the ports gone; nucleus still answering), then nucleus removed.
#
# A container runs neither systemd nor SELinux: the service mode and the
# policy enforcing are left for a RHEL machine (DOCS.md "Red Hat Enterprise
# Linux"'s checklist).
#
# On Linux with docker:
#
#   scripts/rhel-test.sh <dist dir> [image...]
set -euo pipefail

dist=${1:?usage: scripts/rhel-test.sh <dist> [image...]}
shift
dist=$(cd "$dist" && pwd)
images=("$@")
[ ${#images[@]} -gt 0 ] || images=(registry.access.redhat.com/ubi8/ubi
                                   registry.access.redhat.com/ubi9/ubi
                                   registry.access.redhat.com/ubi10/ubi)

shopt -s nullglob
rpms=("$dist"/nucleus-[0-9]*.rpm)
[ ${#rpms[@]} = 1 ] || { echo "rhel-test: not one nucleus .rpm in $dist: ${rpms[*]}" >&2; exit 1; }
rpm=$(basename "${rpms[0]}")
policy=("$dist"/nucleus-selinux-*.noarch.rpm)
selinux=
[ ${#policy[@]} = 1 ] && selinux=$(basename "${policy[0]}")

# Pulled, retried; Docker Hub's names from Google's mirror when its login
# fails (2026-12-16: "failed to fetch oauth token").
pull() {
  local _
  for _ in 1 2 3 4 5; do
    timeout 600 docker pull -q "$1" >/dev/null && return 0
    case $1 in
      */*.*/*) ;;
      *) timeout 600 docker pull -q "mirror.gcr.io/library/$1" >/dev/null &&
           docker tag "mirror.gcr.io/library/$1" "$1" && return 0 ;;
    esac
    sleep 30
  done
  echo "rhel-test: cannot pull $1" >&2
  return 1
}

first="SELECT 'installed' AS x"
for image in "${images[@]}"; do
  echo "== $image"
  pull "$image"
  timeout 1800 docker run --rm -v "$dist:/dist:ro" -e "RPM=$rpm" -e "POLICY=$selinux" -e "FIRST=$first" "$image" sh -euc '
    . /etc/os-release; echo "$PRETTY_NAME, rpm $(rpm -q --qf "%{VERSION}" rpm)"
    dnf install -y -q "/dist/$RPM" >/dev/null
    nucleus --version
    nucleus sql :memory: -c "$FIRST" | grep -q installed
    echo "first query: ok"
    if [ -n "$POLICY" ]; then
      # The targeted policy and its tools; the module linked with the
      # neverallow rules of the policy checked (off by default: slower).
      dnf install -y -q selinux-policy-targeted policycoreutils policycoreutils-python-utils libselinux-utils >/dev/null
      conf=/etc/selinux/semanage.conf
      if grep -q "^expand-check" $conf; then sed -i "s/^expand-check.*/expand-check = 1/" $conf; else echo "expand-check = 1" >> $conf; fi
      dnf install -y -q "/dist/$POLICY" >/dev/null
      semodule -l | grep -qx nucleus || { echo "rhel-test: the module nucleus is not installed" >&2; exit 1; }
      semanage port -l | grep -Eq "^nucleus_port_t +tcp +20035-20040\$" ||
        { semanage port -l | grep nucleus >&2; echo "rhel-test: 20035-20040 not nucleus_port_t" >&2; exit 1; }
      # systemd starts the server under NoNewPrivileges (the unit
      # service.rs writes): the exec into nucleus_t must be allowed so, else
      # it stays init_t and cannot read its database (found on AlmaLinux 9
      # enforcing, gh #52).  Checked in the policy built (sesearch reads
      # the file; no running SELinux needed).
      dnf install -y -q setools-console >/dev/null 2>&1 || true
      if command -v sesearch >/dev/null; then
        sesearch -A -s init_t -t nucleus_t -c process2 -p nnp_transition /etc/selinux/targeted/policy/policy.* | grep -q nnp_transition ||
          { echo "rhel-test: init_t may not enter nucleus_t under NoNewPrivileges (nnp_transition)" >&2; exit 1; }
        sesearch -T -s init_t -t nucleus_exec_t -c process /etc/selinux/targeted/policy/policy.* | grep -q nucleus_t ||
          { echo "rhel-test: systemd running nucleus does not enter nucleus_t" >&2; exit 1; }
        echo "SELinux policy: systemd enters nucleus_t (with NoNewPrivileges)"
      fi
      fc=/etc/selinux/targeted/contexts/files/file_contexts
      for t in nucleus_exec_t nucleus_conf_t nucleus_var_lib_t nucleus_log_t; do
        grep -q ":$t:" $fc || { echo "rhel-test: no file has $t" >&2; exit 1; }
      done
      # The labels of the paths (shown; selabel_lookup needs no running SELinux).
      for p in /usr/bin/nucleus /usr/local/lib/nucleus/nucleus /etc/nucleus/nucleus.conf \
               /var/lib/nucleus/data /var/lib/nucleus-b/data /var/log/nucleus/nucleus.log; do
        printf "%s: " "$p"; selabel_lookup -b file -k "$p" 2>&1 | tail -1
      done | tee /tmp/labels
      for want in "/usr/bin/nucleus: .*:nucleus_exec_t:" "/etc/nucleus/nucleus.conf: .*:nucleus_conf_t:" \
                  "/var/lib/nucleus/data: .*:nucleus_var_lib_t:" "/var/lib/nucleus-b/data: .*:nucleus_var_lib_t:"; do
        if grep -q "Default context" /tmp/labels; then grep -q "$want" /tmp/labels ||
          { echo "rhel-test: not labelled as it should be: $want" >&2; exit 1; }; fi
      done
      echo "SELinux policy: installed"
      # An instance port an administrator gave the type (as the install
      # notes): given back at the removal, or the module cannot go.
      semanage port -N -a -t nucleus_port_t -p tcp 20041
      dnf remove -y nucleus-selinux 2>&1 | grep "given back" ||
        { echo "rhel-test: port 20041 not given back" >&2; exit 1; }
      ! semodule -l | grep -qx nucleus || { echo "rhel-test: the module stayed" >&2; exit 1; }
      ! semanage port -l | grep -q "^nucleus_port_t" || { echo "rhel-test: the ports stayed" >&2; exit 1; }
      nucleus sql :memory: -c "$FIRST" | grep -q installed
      echo "SELinux policy: removed"
    fi
    dnf remove -y -q nucleus >/dev/null
    hash -r; [ ! -e /usr/bin/nucleus ] && ! command -v nucleus >/dev/null || { echo "rhel-test: nucleus stayed" >&2; ls -l /usr/bin/nucleus "$(command -v nucleus)" >&2; rpm -qf /usr/bin/nucleus >&2; exit 1; }
    echo "removed"'
done
echo "rhel-test: all passed"
