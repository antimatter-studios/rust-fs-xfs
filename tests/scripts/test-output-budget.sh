#!/usr/bin/env bash
# Exercise rust-fs-core's output rule through the same tier runner CI uses.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

run_tier() {
    local amount=$1 command_status=$2
    status=0
    out="$(FS_CORE_CALLER="$work" bash "$REPO/../rust-fs-core/scripts/tier.sh" \
        budget-test budget-test "$lines" "$bytes" -- bash -c '
            if [ "$1" = lines ]; then
                for ((i = 0; i < $2; i++)); do printf "line\n"; done
            else
                printf "%*s" "$2" x
            fi
            exit "$3"
        ' emit "$unit" "$amount" "$command_status" 2>&1)" || status=$?
}

expect() {
    local wanted_status=$1 wanted_message=$2
    if [ "$status" != "$wanted_status" ] || [[ "$out" != *"$wanted_message"* ]]; then
        printf 'Expected exit %s and "%s", got exit %s:\n%s\n' "$wanted_status" "$wanted_message" "$status" "$out" >&2
        exit 1
    fi
}

for unit in lines bytes; do
    case "$unit" in
        lines) lines=10; bytes=0; count=-l ;;
        bytes) lines=0; bytes=10; count=-c ;;
    esac
    run_tier 11 0
    expect 0 "WARNING over budget: budget-test printed 11 $unit (budget 10, fails above 11)"
    [ "$(wc "$count" < "$work/tmp/logs/budget-test.log" | tr -d ' ')" = 11 ] || {
        printf 'Expected the log to retain all 11 %s\n' "$unit" >&2
        exit 1
    }

    run_tier 12 0
    expect 65 "FAILED, more than 10% over budget: budget-test passed, but printed 12 $unit (budget 10, fails above 11)"

    run_tier 12 7
    expect 7 "budget-test: FAILED (exit 7)"
done

echo "PASS  output budgets warn at 110% and fail above"
