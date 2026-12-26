# tests/cli/lib.sh — what every tests/cli/test-*.sh sources.
#
# The house style: `ok`/`fail`, a `fails` counter, `set -uo pipefail` (not
# -e, so later checks still run after one fails), a sandbox under the
# repository's tmp/, and `finish` last, which prints the count
# `scripts/ci-test.sh --gate` reads and the trailing `<name>: all checks
# passed` line scripts/test-cli.sh requires.
#
# The tools are whatever PATH finds: scripts/test-cli.sh has already made
# sure they are ours, and that the images are there, before any file runs.
set -uo pipefail

NAME="$(basename "$0" .sh)"
REPO="$(cd "$(dirname "$0")/../.." && pwd -P)"
# On Windows (Git Bash) the tools are Windows programs and cannot open /d/a/...;
# D:/a/... is the same directory in a form both they and bash read.
if command -v cygpath >/dev/null 2>&1; then REPO="$(cygpath -m "$REPO")"; fi
CRATE="$(sed -n 's/^name *= *"\(.*\)"/\1/p' "$REPO/Cargo.toml" | head -n 1)"
SHARE="$REPO/.vm-share"

passed=0
fails=0
ok() { passed=$((passed + 1)); }
fail() {
    echo "FAIL  $NAME: $*" >&2
    fails=$((fails + 1))
}

# check DESCRIPTION COMMAND...: ok if COMMAND succeeds, else fail naming it.
check() {
    local what="$1"
    shift
    if "$@"; then ok; else fail "$what"; fi
}

# jq_check DESCRIPTION FILTER FILE: ok if jq -e FILTER holds for FILE.
# FILE is read on stdin, so bash opens it: a Windows jq cannot open the /proc
# path that <(...) is there.
jq_check() {
    local what="$1" filter="$2" file="$3"
    if jq -e "$filter" <"$file" >/dev/null 2>&1; then
        ok
    else
        fail "$what: jq -e '$filter' is false for: $(head -c 2000 "$file")"
    fi
}

# need_fixture NAME...: every named kernel-made image or manifest is in
# .vm-share, or this file fails at once naming the task that builds them.
# Never a skip. (scripts/test-cli.sh checks the images before any file
# runs; this is the same rule for a file run on its own.)
need_fixture() {
    local name
    for name in "$@"; do
        if [ ! -f "$SHARE/$name" ]; then
            fail ".vm-share/$name is missing; build it with \`chore fixtures -- cli\`"
            finish
        fi
    done
}

# copy_image SOURCE DEST: a private copy to write to, never the fixture
# itself. A clone where the filesystem has them (APFS), holes kept where
# it does not: the images are 320 MiB and almost all of it is holes.
copy_image() {
    cp -c "$1" "$2" 2>/dev/null ||
        cp --reflink=auto --sparse=always -- "$1" "$2" 2>/dev/null ||
        cp --sparse=always -- "$1" "$2" 2>/dev/null ||
        cp "$1" "$2"
}

# copy_embedded_image SOURCE DEST: a private image with a 1 MiB hole in
# front of it. Linux can clone the source directly into the shifted range.
copy_embedded_image() {
    local source="$1" dest="$2" status=0 size

    if [ "$(uname -s)" = Linux ] && command -v python3 >/dev/null; then
        python3 - "$source" "$dest" <<'PYTHON' || status=$?
import errno
import fcntl
import struct
import sys

with open(sys.argv[1], "rb") as source, open(sys.argv[2], "wb") as dest:
    prefix = 1 << 20
    dest.truncate(prefix)
    # Linux's struct file_clone_range with a zero length clones through EOF.
    request = getattr(fcntl, "FICLONERANGE", 0x4020940D)
    source_range = struct.pack("=qQQQ", source.fileno(), 0, 0, prefix)
    try:
        fcntl.ioctl(dest, request, source_range)
    except OSError as error:
        if error.errno in (
            errno.EOPNOTSUPP, errno.ENOTTY, errno.EXDEV,
            errno.EINVAL, errno.ENOSYS, errno.EPERM,
        ):
            sys.exit(2)
        raise
PYTHON
        case "$status" in
            0) return 0 ;;
            2) ;;
            *) return "$status" ;;
        esac
    fi

    size="$(wc -c <"$source")" || return
    # A failed clone may have written bytes where the sparse copy skips zeros.
    : >"$dest" &&
        truncate -s "$((1048576 + size))" "$dest" &&
        dd if="$source" of="$dest" bs=1048576 seek=1 conv=sparse,notrunc status=none
}

# poke FILE OFFSET: invert the byte at OFFSET, in place.
poke() {
    local file="$1" at="$2" byte
    byte="$(od -An -tu1 -j "$at" -N1 "$file" | tr -d ' ')"
    printf "\\$(printf '%03o' $((255 - byte)))" |
        dd of="$file" bs=1 seek="$at" conv=notrunc status=none
}

mkdir -p "$REPO/tmp"
SANDBOX="$(mktemp -d "$REPO/tmp/cli-$NAME.XXXXXX")"
if command -v cygpath >/dev/null 2>&1; then
    SANDBOX="$(cygpath -m "$SANDBOX")"
    # jq.exe ends every line it prints with CRLF, and a listing built from
    # it then never equals one built in bash. pipefail keeps jq -e's status.
    jq() { command jq "$@" | tr -d '\r'; }
fi
trap 'rm -rf "$SANDBOX"' EXIT HUP INT TERM

finish() {
    if [ "$fails" -gt 0 ]; then
        echo "test result: FAILED. $passed passed; $fails failed"
        exit 1
    fi
    echo "test result: ok. $passed passed; 0 failed"
    echo "$NAME: all checks passed"
    exit 0
}
