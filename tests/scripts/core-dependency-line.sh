#!/usr/bin/env bash
# XFS enables core's ffi feature behind its own off-by-default ffi
# feature and adopts rust-fs-core 0.7.2 (#641). Fresh resolves stay on
# that exact release in both dependency sections.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"

awk '
    /^\[/ { section = $0 }
    /^rust-fs-core[[:space:]]*=/ {
        if (section == "[dependencies]" || section == "[dev-dependencies]") {
            if ($0 ~ /[,{][[:space:]]*version[[:space:]]*=[[:space:]]*"=0\.7\.2"[[:space:]]*[,}]/) {
                compatible[section] = 1
            }
        }
    }
    END {
        if (!compatible["[dependencies]"] || !compatible["[dev-dependencies]"]) {
            print "FAIL XFS must require rust-fs-core =0.7.2 in both dependencies and dev-dependencies for fs_core::ffi"
            exit 1
        }
    }
' "$REPO/Cargo.toml" >&2

echo "PASS fresh resolves stay on rust-fs-core =0.7.2 for fs_core::ffi"
