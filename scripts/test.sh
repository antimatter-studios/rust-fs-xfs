#!/usr/bin/env bash
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

if [[ "${1:-}" == "--print-temp-dir" ]]; then
    exec "$REPO/scripts/with-test-temp.sh" --print-temp-dir
fi

# --features cli,ffi: the command-line tools (the `rust-fs-xfs` target
# requires it) and the C ABI (rust-fs-core#641), so every tier reaches
# their tests. The library a consumer links is built with neither, and gains
# nothing from them.
"$REPO/scripts/with-test-temp.sh" cargo test --features cli,ffi "$@"
