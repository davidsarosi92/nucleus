#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# Elle's verdict on the simulator's transaction histories (PLAN.md §M21):
# the files `transactions_under_faults` writes into NUCLEUS_ELLE_OUT —
# seed-<n>.<model>.edn, the model strict-serializable with the oracle,
# serializable with hybrid clocks — each checked by elle-cli's
# list-append checker against its model.  Fails when any history is not.
#
#   NUCLEUS_ELLE_OUT=/abs/dir NUCLEUS_SIM_CASES=1000 \
#     cargo test --release -p nucleus-raft --test sim transactions_under_faults
#   ELLE_JAR=/abs/elle-cli-0.1.11-standalone.jar ELLE_JAVA=…/java \
#     scripts/sim-elle.sh /abs/dir        # Java 21 or later
set -euo pipefail
dir=${1:?usage: sim-elle.sh <directory of histories>}
jar=${ELLE_JAR:?ELLE_JAR: the standalone jar of elle-cli}
java=${ELLE_JAVA:-java}
bad=0
checked=0
# (A pattern of its own: bash 3.2 takes a dollar sign before a quote in
# a command substitution for ANSI-C quoting.)
verdict_line='[.]edn[[:space:]]+(true|false|unknown)$'
unknown=0
for model in strict-serializable serializable; do
  files=()
  while IFS= read -r f; do files+=("$f"); done < <(find "$dir" -name "*.$model.edn" | sort)
  [ ${#files[@]} -eq 0 ] && continue
  # A hundred a run: one JVM for many, its memory bounded.
  for ((i = 0; i < ${#files[@]}; i += 100)); do
    out=$("$java" -Xmx2g -jar "$jar" --model list-append \
      --consistency-models "$model" "${files[@]:i:100}" 2>&1) || true
    verdicts=$(printf '%s\n' "$out" | grep -E "$verdict_line" || true)
    while read -r f verdict; do
      if [ "$verdict" = true ]; then
        checked=$((checked + 1))
      elif [ "$verdict" = unknown ]; then
        # Too few transactions, or none touching another's keys: an
        # empty graph, nothing to judge.
        unknown=$((unknown + 1))
      elif [ "$verdict" = false ]; then
        echo "not $model: $f"
        bad=$((bad + 1))
        checked=$((checked + 1))
      fi
    done <<<"$verdicts"
  done
done
echo "elle: $checked histories checked, $bad not as their model ($unknown too small to judge)"
[ "$checked" -gt 0 ] && [ "$bad" -eq 0 ]
