#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# A release's files copied to an S3-compatible bucket (PLAN.md §M28 D5),
# DigitalOcean Spaces by the release workflow: a mirror of the GitHub
# release's downloads, readable by anyone.
#
#   releases/<tag>/…   every file of the release (the packages, the
#                      installers, SHA256SUMS and its signature, the
#                      key, the bill of materials); never changed again
#   latest/…           the newest release's files (one without a suffix:
#                      not v1.0.0-rc.1), the older ones' removed;
#                      latest/VERSION names its tag
#   install.sh,        the newest release's install scripts, at the top:
#   install.ps1        curl -fsSL https://download.nucleusdb.org/install.sh | sh
#
# With the aws command (on GitHub's runners) and its credentials in
# AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY:
#
#   scripts/release-mirror.sh <dist dir> <bucket> <endpoint URL> <tag>
#
# e.g. scripts/release-mirror.sh dist nucleus https://fra1.digitaloceanspaces.com v0.2.1
set -euo pipefail

dist=${1:?usage: scripts/release-mirror.sh <dist dir> <bucket> <endpoint URL> <tag>}
bucket=${2:?usage: scripts/release-mirror.sh <dist dir> <bucket> <endpoint URL> <tag>}
endpoint=${3:?usage: scripts/release-mirror.sh <dist dir> <bucket> <endpoint URL> <tag>}
tag=${4:?usage: scripts/release-mirror.sh <dist dir> <bucket> <endpoint URL> <tag>}
# Spaces ignores the region; the command wants one.
export AWS_DEFAULT_REGION=${AWS_DEFAULT_REGION:-us-east-1}

# Each up to three times: one upload that timed out stopped v0.4.8's.
s3() {
  local try
  for try in 1 2 3; do
    if aws s3 "$@" --endpoint-url "$endpoint" --only-show-errors --no-progress; then
      return 0
    fi
    echo "release-mirror: aws s3 $1 failed (try $try of 3)" >&2
    [ "$try" = 3 ] || sleep "${RETRY_WAIT:-$((try * 15))}"
  done
  return 1
}

# A tag's files never change: cached for a year.  The newest ones: for
# five minutes, so the next release is seen soon.
s3 cp "$dist/" "s3://$bucket/releases/$tag/" --recursive --acl public-read \
  --cache-control "public, max-age=31536000, immutable"
echo "release-mirror: releases/$tag/ ($(find "$dist" -type f | wc -l | tr -d ' ') files)"

case "$tag" in
  *-*) echo "release-mirror: $tag has a suffix, latest/ kept" ;;
  *)
    printf '%s\n' "$tag" > "$dist/VERSION"
    s3 sync "$dist/" "s3://$bucket/latest/" --delete --acl public-read \
      --cache-control "public, max-age=300"
    rm "$dist/VERSION"
    # As text, which irm hands to iex as a string (bytes it would not).
    here=$(cd "$(dirname "$0")" && pwd)
    for f in install.sh install.ps1; do
      s3 cp "$here/$f" "s3://$bucket/$f" --acl public-read \
        --cache-control "public, max-age=300" --content-type "text/plain; charset=utf-8"
    done
    echo "release-mirror: latest/ is $tag, install.sh and install.ps1 at the top" ;;
esac
