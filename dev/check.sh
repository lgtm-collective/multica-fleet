#!/usr/bin/env bash
# Token-sparing check: prints nothing but "OK <step>" on success; on failure only the relevant
# error lines (capped). Full log of each step stays in $LOG_DIR for targeted grep/sed.
# Usage: nix develop -c dev/check.sh [fmt|clippy|test|all] [test-name-filter]
set -uo pipefail

step=${1:-all}
filter=${2:-}
LOG_DIR=${LOG_DIR:-${TMPDIR:-/tmp}/fleet-check}
MAX=${MAX_LINES:-40}
mkdir -p "$LOG_DIR"

run() { # name, command...
  local name=$1 log="$LOG_DIR/$1.log"
  shift
  if "$@" >"$log" 2>&1; then
    echo "OK $name"
    return 0
  fi
  echo "FAIL $name (full log: $log)"
  case $name in
    fmt) grep -E '^Diff in' "$log" | head -n "$MAX" ;;
    clippy)
      # only diagnostics, no "Compiling"/"Checking"/"Downloaded" progress
      grep -vE '^\s*(Compiling|Checking|Downloaded|Downloading|Fresh|Finished|Blocking|Updating)\b' "$log" | head -n "$MAX" ;;
    test)
      grep -E '^(test .* FAILED|failures:|---- .* ----|thread .* panicked|error(\[|:))' "$log" -A3 | head -n "$MAX" ;;
  esac
  return 1
}

rc=0
case $step in fmt | all) run fmt cargo fmt --all --check || rc=1 ;; esac
case $step in clippy | all) run clippy cargo clippy --workspace --all-targets --locked --quiet -- -D warnings || rc=1 ;; esac
case $step in test | all)
  if [ -n "$filter" ]; then
    run test cargo test --workspace --locked --quiet -- "$filter" || rc=1
  else
    run test cargo test --workspace --locked --quiet || rc=1
  fi
  ;;
esac
exit $rc
