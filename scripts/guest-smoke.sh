#!/usr/bin/env bash
#
# guest-smoke.sh — the harness guest boots, and this repository's guest
# tooling answers in it: xfsprogs, a writable share, a loop device, and a
# command's exit status coming back. NOT the suite: every test `chore
# test:vm` would run already runs in CI's own jobs, so a second in-guest
# run would repeat them. A developer on a Mac runs that suite themselves;
# this is the one job that notices the in-guest path itself rotting.
#
# Quiet like a tier: everything goes to tmp/logs/guest-smoke.log, a pass
# prints the verdict naming it, and a failure prints the verdict, the status
# and the log's tail, where the failed check names itself.
set -euo pipefail

HARNESS=../fs-linux-test-harness/scripts/vm.sh
LOG=tmp/logs/guest-smoke.log

# THE ORACLE TAR IS BUILT HERE, ON THE HOST, before the guest that only
# installs it boots: scripts/vm-setup.sh never compiles it. CI's guest
# smoke job runs this script directly, so this is what makes the tar exist
# there, and it is the same command a workstation runs.
scripts/oracle/build.sh

fail() { echo "guest-smoke: $1" >&2; exit 1; }

smoke() {
    [ -x "$HARNESS" ] || fail "$HARNESS is missing -- run 'chore siblings'."

    "$HARNESS" up || fail "the guest did not boot"
    # Whatever ends the run, the guest does not stay up for the next job.
    trap '"$HARNESS" down || true' EXIT
    share="$("$HARNESS" config | sed -n 's/^share\.guest=//p')"
    [ -n "$share" ] || fail "the harness named no guest share to write to"

    # Each check runs where the boot above left the guest, and a non-zero
    # status is its name: a check that cannot run fails rather than passing
    # quietly.
    check() {
        "$HARNESS" exec "$2" || fail "$1"
    }

    # The tools vm-setup.sh proves present, so a guest that booted without
    # its provision fails here rather than in the first test that needs one.
    check "the guest's oracle tools are installed" \
        'command -v mkfs.xfs xfs_db xfs_repair xfs_logprint xfs_io mount losetup sfdisk'
    check "the share is writable" \
        "$(printf 'touch %s/.guest-smoke && rm -f %s/.guest-smoke' "$share" "$share")"
    check "a loop device can be allocated" "$(printf \
        'f=%s/.guest-smoke.loop; truncate -s 1M "$f" && dev=$(losetup -f --show "$f") && losetup -d "$dev" && rm -f "$f"' \
        "$share")"

    # A command's exit status has to come back, or a check inside the guest
    # could not tell a pass from a failure.
    local status=0
    "$HARNESS" exec 'exit 7' || status=$?
    [ "$status" -eq 7 ] || fail "a command's exit status did not come back (got $status, wanted 7)"
}

mkdir -p "$(dirname "$LOG")"
status=0
( smoke ) >"$LOG" 2>&1 || status=$?
if [ "$status" -eq 0 ]; then
    # One outcome per check, then the executed-case line, in the shape
    # ci-test.sh counts and test-outcomes.py lists.
    outcomes=tmp/logs/guest-smoke-outcomes.log
    {
        printf 'running 4 tests\n'
        printf 'test guest-smoke::oracle_tools_are_installed ... ok\n'
        printf 'test guest-smoke::share_is_writable ... ok\n'
        printf 'test guest-smoke::loop_device_can_be_allocated ... ok\n'
        printf 'test guest-smoke::exit_status_comes_back ... ok\n'
        printf 'test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n'
    } | tee "$outcomes"
    scripts/ci-test.sh --gate 4 "$outcomes" "the guest smoke checks"
    echo "guest-smoke: the guest booted, and its tools, share, loop device and exit status answer ($LOG)"
else
    tail -n 20 "$LOG" >&2
    echo "guest-smoke: failed (exit $status); see $LOG" >&2
    exit "$status"
fi
