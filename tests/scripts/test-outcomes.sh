#!/usr/bin/env bash
# test-outcomes.sh -- scripts/test-outcomes.py names every test a cargo log ran,
# with its outcome, and refuses a log that does not account for every test it
# says it ran. Checked against a synthetic log, so it needs no build. The log
# is a --nocapture one, as every tier here runs: a test's own output lands in
# the middle of libtest's lines, and the outcomes must still come out right.
#
#   bash tests/scripts/test-outcomes.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TOOL="$REPO/scripts/test-outcomes.py"
fails=0
fail() { echo "FAIL  test-outcomes: $*" >&2; fails=$(( fails + 1 )); }

work="$(mktemp -d "${TMPDIR:-/tmp}/test-outcomes.XXXXXX")"
trap 'rm -rf "$work"' EXIT

esc=$'\x1b'
cat > "$work/a.log" <<LOG
${esc}[1m${esc}[92m     Running${esc}[0m unittests src/lib.rs (target/debug/deps/fs_xfs-6f5551945c596528)

running 3 tests
replaying test tree::tests::reads ... inodeok/
dir-btree-format.bin
test shared_name ... hashname agrees on 33 names
ok
110test refuses_garbage - should panic ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

${esc}[1m${esc}[92m     Running${esc}[0m tests/readback.rs (target/test-opt/deps/readback-0123456789abcdef)

running 3 tests
test shared_name ... ok
test slow_one ... ignored, needs the VM

thread 'broken' panicked at tests/readback.rs:9:5:
test broken ... FAILED

failures:

failures:
    broken

test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s

${esc}[1m${esc}[92m     Running${esc}[0m tests/empty.rs (target/test-opt/deps/empty-0123456789abcdef)

running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

   Doc-tests fs_xfs

running 1 test
test src/lib.rs - open (line 12) ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
LOG

want=$(printf '%s\n' \
    $'Doc-tests fs_xfs::src/lib.rs - open (line 12)\tok' \
    $'tests/readback.rs::broken\tFAILED' \
    $'tests/readback.rs::shared_name\tok' \
    $'tests/readback.rs::slow_one\tignored' \
    $'unittests src/lib.rs::refuses_garbage - should panic\tok' \
    $'unittests src/lib.rs::shared_name\tok' \
    $'unittests src/lib.rs::tree::tests::reads\tok')
got=$(python3 -I "$TOOL" list "$work/a.log") && [ "$got" = "$want" ] ||
    fail "list does not name every test by its target, with its outcome: $got"

python3 -I "$TOOL" list "$work/a.log" "$work/a.tsv" || fail "list refused a log it reads"
python3 -I "$TOOL" compare "$work/a.tsv" "$work/a.tsv" >/dev/null ||
    fail "a list does not match itself"

# An ignore that became a pass: the line and the target's totals both change.
sed -e 's/^test slow_one .*/test slow_one ... ok/' \
    -e 's/1 passed; 1 failed; 1 ignored/2 passed; 1 failed; 0 ignored/' \
    "$work/a.log" > "$work/changed.log"
python3 -I "$TOOL" list "$work/changed.log" "$work/changed.tsv" || fail "list refused the changed log"
if out=$(python3 -I "$TOOL" compare "$work/a.tsv" "$work/changed.tsv"); then
    fail "an outcome that changed is not a difference"
elif ! grep -qxF $'changed\ttests/readback.rs::slow_one\tignored -> ok' <<< "$out"; then
    fail "an outcome that changed does not name the test: $out"
fi

sed -e 's/^test broken .*/test renamed ... FAILED/' -e 's/^    broken$/    renamed/' \
    "$work/a.log" > "$work/renamed.log"
python3 -I "$TOOL" list "$work/renamed.log" "$work/renamed.tsv" || fail "list refused the renamed log"
out=$(python3 -I "$TOOL" compare "$work/a.tsv" "$work/renamed.tsv")
status=$?
[ "$status" -ne 0 ] && grep -qxF $'added\ttests/readback.rs::renamed\tFAILED' <<< "$out" &&
    grep -qxF $'removed\ttests/readback.rs::broken\tFAILED' <<< "$out" ||
    fail "a renamed test is not one removed and one added: $out"

# Each refusal writes no list.
refused() {
    local why="$1" log="$2"
    if python3 -I "$TOOL" list "$log" "$log.tsv" 2>/dev/null; then
        fail "$why is not refused"
    elif [ -e "$log.tsv" ]; then
        fail "$why is refused but still writes a list"
    fi
}
grep -v '^test slow_one ' "$work/a.log" > "$work/short.log"
refused "a target with fewer names than it ran" "$work/short.log"
sed 's/1 passed; 1 failed; 1 ignored/2 passed; 0 failed; 1 ignored/' "$work/a.log" > "$work/total.log"
refused "a test result line that disagrees with the outcomes" "$work/total.log"
sed 's/^    broken$/    never_ran/' "$work/a.log" > "$work/stranger.log"
refused "a failure the target never ran" "$work/stranger.log"
grep -v '^test result: ok. 1 passed; 0 failed; 0 ignored' "$work/a.log" > "$work/noresult.log"
refused "a target with no test result line" "$work/noresult.log"
: > "$work/empty.log"
refused "a log with no tests" "$work/empty.log"

[ "$fails" -eq 0 ] || exit 1
echo "PASS  test-outcomes.py lists each test's outcome, and refuses a log that does not add up"
