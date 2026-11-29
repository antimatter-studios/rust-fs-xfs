#!/usr/bin/env bash
# fixture-digests.sh -- scripts/fixture-digests.py writes a SHA-256 manifest of
# a fixture directory and refuses one whose files differ from it. Checked on a
# small synthetic directory holding a sparse image, so it needs no fixtures.
#
#   bash tests/scripts/fixture-digests.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TOOL="$REPO/scripts/fixture-digests.py"
fails=0
fail() { echo "FAIL  fixture-digests: $*" >&2; fails=$(( fails + 1 )); }

work="$(mktemp -d "${TMPDIR:-/tmp}/fixture-digests.XXXXXX")"
trap 'rm -rf "$work"' EXIT

# A 64 MiB image that is all holes but one block, and a small file beside it.
mkdir -p "$work/share"
python3 -I - "$work/share/xfs-sparse.img" <<'PY'
import sys
with open(sys.argv[1], "wb") as f:
    f.truncate(64 << 20)
    f.seek(1 << 20)
    f.write(b"XFSB" * 1024)
PY
printf 'manifest\n' > "$work/share/xfs-sparse.manifest"

python3 -I "$TOOL" write "$work/share" "$work/digests" >/dev/null ||
    fail "write refused a directory it can read"
[ "$(wc -l < "$work/digests" | tr -d ' ')" = 2 ] || fail "the manifest does not list both files"
want="$(python3 -I -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' \
    "$work/share/xfs-sparse.img")"
grep -qxF "$want  ./xfs-sparse.img" "$work/digests" || fail "the image's line is not its SHA-256"
python3 -I "$TOOL" check "$work/share" "$work/digests" >/dev/null ||
    fail "check refused the directory the manifest was written from"

# A file the manifest does not list is named, and is not a failure.
printf 'later\n' > "$work/share/scratch-note"
out="$(python3 -I "$TOOL" check "$work/share" "$work/digests")" || fail "an extra file failed the check"
grep -qF 'not judged: ./scratch-note' <<< "$out" || fail "an extra file is not named"

# One byte changed inside a hole, and a file gone: each refused.
cp -p "$work/share/xfs-sparse.img" "$work/saved.img"
printf 'x' | dd of="$work/share/xfs-sparse.img" bs=1 seek=$(( 32 << 20 )) conv=notrunc 2>/dev/null
python3 -I "$TOOL" check "$work/share" "$work/digests" >/dev/null 2>&1 &&
    fail "a changed byte was not refused"
mv "$work/saved.img" "$work/share/xfs-sparse.img"
rm "$work/share/xfs-sparse.manifest"
python3 -I "$TOOL" check "$work/share" "$work/digests" >/dev/null 2>&1 &&
    fail "a missing file was not refused"

: > "$work/empty"
python3 -I "$TOOL" check "$work/share" "$work/empty" >/dev/null 2>&1 &&
    fail "an empty manifest was not refused"

[ "$fails" -eq 0 ] || exit 1
echo "PASS  fixture-digests.py proves unpacked fixtures equal what was packed"
