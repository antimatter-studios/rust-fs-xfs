#!/usr/bin/env bash
#
# ci-cache-no-target.sh -- NO WORKFLOW CACHES target/.
#
# A cached target/ holds every test program of the run that saved it. A job
# that restores one unpacks all of it before building its own beside it, so
# the job holds two builds on a self-hosted runner's work volume, which has a
# 10 GiB limit. The caches keep Cargo's downloads (~/.cargo/registry and
# ~/.cargo/git) and nothing built.
#
# Parsed as YAML, not scanned by line. The check is proven to refuse before it
# is trusted: a workflow that caches target, ./target, target/ or a path under
# target must each be refused.
#
#   bash tests/scripts/ci-cache-no-target.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fails=0
fail() { echo "FAIL  ci-cache-no-target: $*" >&2; fails=$(( fails + 1 )); }

command -v python3 >/dev/null 2>&1 || { fail "python3 is required"; exit 1; }
python3 -c 'import yaml' 2>/dev/null ||
    { fail "the python3 yaml module is required (pip install pyyaml)"; exit 1; }

work="$(mktemp -d "${TMPDIR:-/tmp}/cache-target-check.XXXXXX")"
trap 'rm -rf "$work"' EXIT

# check WORKFLOW... -> prints `file: job` for each cache step holding target/,
# exits 1 if there is any, or if there is no cache step at all.
check() {
    python3 - "$@" <<'PY'
import sys, yaml

found = []
caches = 0
for path in sys.argv[1:]:
    jobs = (yaml.safe_load(open(path)) or {}).get("jobs") or {}
    for name, job in jobs.items():
        for step in (job or {}).get("steps") or []:
            if not str(step.get("uses", "")).startswith(("actions/cache", "./.github/actions/cargo-cache")):
                continue
            caches += 1
            for p in str((step.get("with") or {}).get("path", "")).split():
                p = p.rstrip("/")
                if p.startswith("./"):
                    p = p[2:]
                if p == "target" or p.startswith("target/"):
                    found.append(f"{path}: {name}")
for line in found:
    print(line)
sys.exit(1 if found or not caches else 0)
PY
}

out="$(check "$REPO"/.github/workflows/*.yml)" || fail "a workflow caches target/: $out"

for path in target ./target target/ target/debug; do
    cat >"$work/bad.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/cache@v4
        with:
          path: |
            ~/.cargo/registry
            $path
          key: k
EOF
    check "$work/bad.yml" >/dev/null && fail "a cache of $path was accepted"
done

[ "$fails" -eq 0 ] || exit 1
echo "PASS  no workflow caches target/"
