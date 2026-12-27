#!/usr/bin/env bash
# The harness v0.17.0 runs QEMU as its only engine and its default, so CI and
# host setup select no engine and keep no reference to the retired one.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"

status=0
git -C "$REPO" grep -niE 'vagrant|FLTH_ENGINE' -- . ':!CHANGELOG.md' ':!tests/scripts/ci-no-vagrant.sh' || status=$?
case "$status" in
    0) echo "FAIL legacy guest engine references remain" >&2; exit 1 ;;
    1) echo "ok no legacy guest engine references" ;;
    *) exit "$status" ;;
esac
