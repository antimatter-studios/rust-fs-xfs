#!/usr/bin/env bash
# XFS uses fs_core::ffi unconditionally. Keep fresh resolves on the 0.5
# line until the migration to Core's opt-in ffi feature (#749).
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"

awk '
    /^\[/ { section = $0 }
    /^rust-fs-core[[:space:]]*=/ {
        if (section == "[dependencies]" || section == "[dev-dependencies]") {
            if ($0 ~ /[,{][[:space:]]*version[[:space:]]*=[[:space:]]*"0\.5"[[:space:]]*[,}]/) {
                compatible[section] = 1
            }
        }
    }
    END {
        if (!compatible["[dependencies]"] || !compatible["[dev-dependencies]"]) {
            print "FAIL XFS must require rust-fs-core 0.5 in both dependencies and dev-dependencies for fs_core::ffi"
            exit 1
        }
    }
' "$REPO/Cargo.toml" >&2

echo "PASS fresh resolves stay on rust-fs-core 0.5 for fs_core::ffi"
