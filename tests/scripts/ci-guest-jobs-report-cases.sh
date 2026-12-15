#!/usr/bin/env bash
# Every job that boots the guest and reports executed cases prints a
# per-test outcome list and the executed-case line, so its outcomes can be
# compared between runs (rust-fs-xfs#642).
#
# The fixtures job, the guest-smoke job and the kernel-new job printed no
# executed-case line, so a memory change could not be shown to have kept
# every test. This guard holds each of them to reporting one:
#
# - test:kernel-new gates its tier log on the console, as test:unit and
#   test:cli do, so `tests executed: N (floor 2)` is printed and a skip in
#   the log still fails the task.
# - build-fixtures.sh reports one outcome per fixture set, and the
#   executed-case line, in both its build and --check paths.
# - guest-smoke.sh reports one outcome per check, and the executed-case
#   line, when the guest smoke passes.
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
fails=0
ok() { echo "ok $*"; }
fail() { echo "FAIL $*" >&2; fails=$((fails + 1)); }

# 1. test:kernel-new gates its tier log on the console.
if python3 - "$REPO/chores.yml" <<'PY'
import sys
import yaml

tasks = yaml.safe_load(open(sys.argv[1]))["tasks"]
joined = "\n".join(tasks["test:kernel-new"]["cmds"])
needle = 'scripts/ci-test.sh --gate 2 tmp/logs/kernel-new.log "the kernel-new tier"'
raise SystemExit(0 if needle in joined else 1)
PY
then ok "test:kernel-new prints tests executed from its tier log"
else fail "test:kernel-new does not gate tmp/logs/kernel-new.log on the console"
fi

# 2. The fixtures job's --check path reports every fixture set and the
# executed-case line. A temporary repository holds a copy of the script and
# the sentinel images the script itself names, so the check runs no VM.
tmp="$(mktemp -d "${TMPDIR:-/tmp}/fixtures-outcomes.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/scripts" "$tmp/.vm-share"
cp "$REPO/scripts/build-fixtures.sh" "$tmp/scripts/build-fixtures.sh"
cp "$REPO/scripts/ci-test.sh" "$tmp/scripts/ci-test.sh"
sed -n '/^SENTINELS="/,/^stress:/p' "$REPO/scripts/build-fixtures.sh" |
    sed 's/^SENTINELS="//; s/"$//' | cut -d: -f2 |
    while IFS= read -r img; do : > "$tmp/.vm-share/$img"; done
out="$(cd "$tmp" && bash scripts/build-fixtures.sh --check 2>&1)"
if printf '%s\n' "$out" | grep -q '^test fixtures::geometry \.\.\. ok$' &&
   printf '%s\n' "$out" | grep -q '^test result: ok\. 11 passed; 0 failed; 0 ignored;' &&
   printf '%s\n' "$out" | grep -q '^tests executed: 11 (floor 11) — the fixture sets$'; then
    ok "build-fixtures.sh --check reports every set and the executed-case line"
else
    fail "build-fixtures.sh --check reported no per-set outcome list: $out"
fi

# 3. The guest smoke reports one outcome per check and the executed-case
# line. It boots the guest, so this holds its source to the lines it
# prints, and bash -n parses it.
if bash -n "$REPO/scripts/guest-smoke.sh" &&
   grep -q 'test result: ok\. 4 passed; 0 failed; 0 ignored;' "$REPO/scripts/guest-smoke.sh" &&
   grep -q 'ci-test.sh --gate 4' "$REPO/scripts/guest-smoke.sh"; then
    ok "guest-smoke.sh reports every check and the executed-case line"
else
    fail "guest-smoke.sh reports no per-check outcome list"
fi

echo "$fails failed"
exit $(( fails > 0 ))
