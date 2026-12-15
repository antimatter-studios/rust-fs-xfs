#!/usr/bin/env bash
# The harness's CI setup installs the QEMU engine's host tools only.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"

status=0
git -C "$REPO" grep -ni vagrant -- .github chores.yml scripts fs-linux-test-harness.toml || status=$?
case "$status" in
    0) echo "FAIL legacy guest engine references remain" >&2; exit 1 ;;
    1) echo "ok no legacy guest engine references" ;;
    *) exit "$status" ;;
esac
