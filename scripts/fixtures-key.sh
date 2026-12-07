#!/usr/bin/env bash
# fixtures-key.sh [TREE]   print the key of TREE's fixtures build (default HEAD)
# fixtures-key.sh --files  print what that key is a hash of, one a line
#
# THE KEY NAMES WHAT A FIXTURES BUILD IS MADE FROM, so ci.yml's fixtures job
# restores the build kept for the same inputs and boots the harness VM only on
# a miss (scripts/kept-fixtures.sh). Two trees with one key make the same
# images, so a build made for one is kept for the other.
#
# What the key hashes:
# - the recipes (scripts/), which is what `chore fixtures` runs: every builder,
#   the geometry table, and the tool pins in scripts/vm-setup.sh (the kernel
#   and the two mkfs versions);
# - the harness's config (fs-linux-test-harness.toml), and its ref AT THE
#   COMMIT ITS TAG NAMES (below);
# - the architecture the build is made on (below);
# - core's pin (chores.yml), the `fixtures` task, and the ci.yml job that
#   runs it, so a change to any of them makes the kept build unusable;
# - GENERATION, which asks for a new build when nothing else changed.
#
# THE HARNESS IS PINNED AT `latest`, A MOVING TAG, so its entry is the commit
# the tag names now, never the word: the images are made by that commit's
# tooling, and a release that moves the tag must make a new key or the images
# the old harness made would answer for ever. A fixed ref is its own answer and
# needs no remote. LINUX_HARNESS_SHA short-circuits the lookup for an
# environment that already resolved it.
#
# THE ARCHITECTURE IS THE HARNESS GUEST'S, the machine whose mkfs.xfs and
# kernel build the images: `uname -m` where the build runs, since a builder
# that borrowed another architecture's guest is not the build this key names.
# FIXTURES_ARCH overrides it, for a test. The images are the same bytes for
# every reader, which is why only the builder's architecture is here.
#
# OVER-INCLUSION IS DELIBERATE. scripts/ holds test and verdict scripts that
# cannot change an image; a change to one of them costs one rebuild, where a
# missed input would keep a stale image passing for ever.
#
# The key is read from the tree by blob, so it needs git and does not depend
# on what is checked out. It asks the harness's remote for one thing only: the
# commit its moving tag names.
set -euo pipefail

# Raise this to ask for a new build when no input changed.
GENERATION=1

die() {
    echo "fixtures-key: $*" >&2
    exit 1
}

# The lines of a two-space-indented block of a YAML file: its `  NAME:` line and
# what is indented under it, up to the next line indented two spaces.
#
# awk reads to the end rather than `exit` at the block's end: an early exit can
# close the pipe while `git show` is still writing, git dies of SIGPIPE, and under
# `set -o pipefail` the caller fails silently.
block() {
    git show "$2:$1" | awk -v start="  $3:" '
        done { next }
        $0 == start { inside = 1; print; next }
        inside && (/^  [^ ]/ || /^[^ ]/) { inside = 0; done = 1; next }
        inside { print }'
}

# A value from a tree's chores.yml, read to the end of the file for the same
# SIGPIPE reason `block` is.
field() {
    git show "$1:chores.yml" | awk -v key="$2" '$1 == key && !found { print $2; found = 1 }'
}

# THE HARNESS AS THE COMMIT ITS PIN NAMES. `latest` is resolved against
# LINUX_HARNESS_URL, the way `chore siblings` resolves it, and a tag that
# cannot be read is an error rather than a key over the word.
harness() {
    local tree="${1:-HEAD}" ref url sha
    ref="$(field "$tree" LINUX_HARNESS_REF:)"
    [ -n "$ref" ] || die "no LINUX_HARNESS_REF in chores.yml"
    case "$ref" in
        latest) ;;
        *) printf '%s\n' "$ref"; return 0 ;;
    esac
    if [ -n "${LINUX_HARNESS_SHA:-}" ]; then
        sha="$LINUX_HARNESS_SHA"
    else
        url="$(field "$tree" LINUX_HARNESS_URL:)"
        [ -n "$url" ] || die "no LINUX_HARNESS_URL in chores.yml"
        # An annotated tag answers with the tag object, so the peeled ref is
        # asked for first and the plain one is the fallback for a lightweight
        # tag, which names its commit directly.
        sha="$(git ls-remote "$url" 'refs/tags/latest^{}' 2>/dev/null | cut -f1)" || sha=""
        [ -n "$sha" ] || sha="$(git ls-remote "$url" refs/tags/latest 2>/dev/null | cut -f1)" || sha=""
    fi
    [[ "$sha" =~ ^[0-9a-f]{40}$ ]] ||
        die "cannot resolve the harness's latest tag; set LINUX_HARNESS_SHA to the commit it names"
    printf '%s\n' "$sha"
}

manifest() {
    local tree="${1:-HEAD}" harness_sha listed
    git rev-parse --verify --quiet "$tree^{tree}" >/dev/null || die "$tree is not a tree"
    # A FAILED RESOLUTION MUST FAIL THE KEY, not hash an empty answer: `die`
    # in a command substitution only ends that subshell, and bash does not
    # exit on an assignment whose substitution failed, so the status is asked
    # for here and again by the case branch below.
    harness_sha="$(harness "$tree")" ||
        die "cannot resolve the harness's latest tag to the commit it names"
    echo "generation=$GENERATION"
    # The machine whose guest builds the images: the harness's, x86_64 in CI.
    printf 'arch %s\n' "${FIXTURES_ARCH:-$(uname -m)}"
    # The recipes, the geometry table and the tool pins in scripts/vm-setup.sh.
    git ls-tree -r "$tree" -- scripts
    # Core's pin. The harness's is the commit its tag names, below. A pin this
    # cannot read is an error: the key would quietly miss it.
    listed="$(git show "$tree:chores.yml" | awk '$1 == "FS_CORE_REF:"')"
    [ "$(printf '%s\n' "$listed" | grep -c .)" = 1 ] || die "chores.yml does not name FS_CORE_REF once"
    printf '%s\n' "$listed"
    printf 'harness %s\n' "$harness_sha"
    listed="$(git ls-tree -r "$tree" -- fs-linux-test-harness.toml)"
    [ -n "$listed" ] || die "fs-linux-test-harness.toml is not in $tree: the key would miss it"
    printf '%s\n' "$listed"
    # What runs the build.
    listed="$(block chores.yml "$tree" fixtures)"
    [ -n "$listed" ] || die "chores.yml has no fixtures task"
    printf '%s\n' "$listed"
    listed="$(block .github/workflows/ci.yml "$tree" fixtures)"
    [ -n "$listed" ] || die "ci.yml has no fixtures job"
    printf '%s\n' "$listed"
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum; else shasum -a 256; fi | cut -d' ' -f1
}

cd "$(dirname "${BASH_SOURCE[0]}")/.."
case "${1:-}" in
    --files) manifest "${2:-HEAD}" ;;
    *)
        # Through a file, and a failed manifest fails here: bash does not
        # exit on an assignment whose substitution failed, so the status is
        # asked for rather than assumed.
        out="$(manifest "${1:-HEAD}")" || exit 1
        printf '%s\n' "$out" | sha256
        ;;
esac
