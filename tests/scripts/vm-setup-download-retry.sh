#!/usr/bin/env bash
#
# vm-setup-download-retry.sh — one dropped connection is not a failed run.
#
# scripts/vm-setup.sh used to download the pinned xfsprogs from kernel.org
# and build it in the guest. The merge-queue run for #547 lost that download
# to "curl: (35) Recv failure: Connection reset by peer", tar was handed
# half an archive ("xz: (stdin): File format not recognized"), and the guest
# provision failed before a single test ran (#570). Nothing about the change
# under test was wrong.
#
# THE DOWNLOAD MOVED INTO THE CONTAINER that builds the tar
# (scripts/oracle/Dockerfile.xfsprogs), so both of its guarantees moved with
# it: a bounded number of retries for the archive, and a pinned SHA-256
# checked before tar sees it. The guest now only installs what the container
# exported. This guard covers both halves, where they are cheap:
#
#   the download retries   the container's curl is asked for retries
#   a missing tar          the provision fails, naming scripts/oracle/build.sh
#   a present tar          extracted into the prefix, and the tools run
#   a second run           needs no tar at all: the prefix answers the pin
#   a cut tar              tar fails, nothing is installed, no prefix remains
#
# The install itself runs a copy of the real vm-setup.sh on the host, with
# every tool it reaches for stubbed on PATH, so it is the script's own
# install step that is under test, not a description of it:
#
#   bash tests/scripts/vm-setup-download-retry.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SETUP="$REPO/scripts/vm-setup.sh"
CONTAINER="$REPO/scripts/oracle/Dockerfile.xfsprogs"
fails=0
ok()   { :; }
fail() { echo "FAIL  $*" >&2; fails=$((fails + 1)); }

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# The pin is one declaration, and the guest reads it instead of restating
# it: a version bump must not be made twice.
version="$(sed -n '1p' "$REPO/scripts/oracle/xfsprogs.pin")"
[[ -n "$version" ]] ||
    { echo "FAIL  scripts/oracle/xfsprogs.pin is empty" >&2; exit 1; }
grep -qF 'scripts/oracle/xfsprogs.pin' "$SETUP" ||
    { echo "FAIL  scripts/vm-setup.sh no longer reads scripts/oracle/xfsprogs.pin" >&2; exit 1; }

# 1. The download is retried where it now happens. A reset that clears up
# must not fail the build, and one that never clears must end, bounded.
grep -Eq -- '--retry-all-errors|--retry([^a-z]|$)' "$CONTAINER" ||
    fail "scripts/oracle/Dockerfile.xfsprogs downloads xfsprogs without a retry"

# The stubs. Everything vm-setup.sh runs that would touch the machine, and
# a python3 that answers the yaml import.
mkdir -p "$tmp/bin"
for tool in apt-get modprobe xfs_repair xfs_logprint xfs_io mount losetup sfdisk python3; do
    printf '#!/usr/bin/env bash\nexit 0\n' > "$tmp/bin/$tool"
done
# The distribution's tools report its own version, so only the pinned
# prefix is accepted.
for tool in mkfs.xfs xfs_db; do
    printf '#!/usr/bin/env bash\necho "%s version 6.1.0"\n' "$tool" > "$tmp/bin/$tool"
done
chmod +x "$tmp/bin/"*

# The tar the container would export: the prefix's own mkfs.xfs, reporting
# the version the pin names. Its paths start with ./ so it extracts like
# `docker cp /out` does.
root="$tmp/root"
mkdir -p "$root/usr/local/xfsprogs-parent/sbin"
printf '#!/usr/bin/env bash\necho "mkfs.xfs version %s"\n' "$version" \
    > "$root/usr/local/xfsprogs-parent/sbin/mkfs.xfs"
chmod +x "$root/usr/local/xfsprogs-parent/sbin/mkfs.xfs"
tar -cf "$tmp/oracle.tar" -C "$root" ./usr/local/xfsprogs-parent
cp "$tmp/oracle.tar" "$tmp/oracle.full.tar"
head -c 512 "$tmp/oracle.full.tar" > "$tmp/oracle.cut.tar"

# The copy: the guest's paths moved under $tmp. A substitution that no
# longer matches is a failure, not a guard quietly testing the guest's
# real paths.
mkdir -p "$tmp/repo/tests/common" "$tmp/repo/scripts/oracle"
echo "\"$root/usr/local/xfsprogs-parent\"" > "$tmp/repo/tests/common/mod.rs"
cp "$REPO/scripts/oracle/xfsprogs.pin" "$tmp/repo/scripts/oracle/xfsprogs.pin"
sed -e "s|^REPO=/repo\$|REPO=$tmp/repo|" \
    -e "s|^PARENT_PREFIX=/usr/local/xfsprogs-parent\$|PARENT_PREFIX=$root/usr/local/xfsprogs-parent|" \
    -e "s| -C /\$| -C $root|" \
    "$SETUP" > "$tmp/vm-setup.sh"
for want in "REPO=$tmp/repo" "PARENT_PREFIX=$root/usr/local/xfsprogs-parent" " -C $root"; do
    grep -qF "$want" "$tmp/vm-setup.sh" ||
        { echo "FAIL  scripts/vm-setup.sh changed shape: no line became '$want'; update this guard" >&2; exit 1; }
done

# run NAME TAR: provision once with TAR as the oracle tar. A missing path
# is how "the container has not built it" is expressed.
run() {
    local name="$1" tar="$2"
    mkdir -p "$tmp/$name"
    env PATH="$tmp/bin:$PATH" FLTH_ORACLE_TAR="$tar" \
        bash "$tmp/vm-setup.sh" > "$tmp/$name/log" 2>&1
    echo $? > "$tmp/$name/status"
}
prefix="$root/usr/local/xfsprogs-parent"
said() { echo "--- vm-setup.sh said:" >&2; sed 's/^/    /' "$tmp/$1/log" >&2; }

# 2. No tar: the provision fails, says how to build one, and installs
# nothing.
rm -rf "$prefix"
run missing "$tmp/no-such.tar"
if [[ "$(cat "$tmp/missing/status")" == 0 ]]; then
    fail "a provision with no tar passed"
    said missing
fi
grep -qF 'scripts/oracle/build.sh' "$tmp/missing/log" ||
    fail "a failed provision does not name scripts/oracle/build.sh"
[[ -e "$prefix" ]] && fail "a failed provision left a prefix behind"
ok

# 3. The tar the container exported: extracted into the prefix, and the
# tools the suite reaches for run from it.
rm -rf "$prefix"
run present "$tmp/oracle.tar"
if [[ "$(cat "$tmp/present/status")" == 0 ]]; then
    ok
else
    fail "a provision with the container's tar failed"
    said present
fi
[[ -x "$prefix/sbin/mkfs.xfs" ]] ||
    fail "the provisioning tar was not extracted into $prefix"
ok

# 4. A second run needs no tar: the prefix already answers the pin, so a
# machine that keeps its disk does not reinstall.
run second "$tmp/no-such.tar"
if [[ "$(cat "$tmp/second/status")" == 0 ]]; then
    ok
else
    fail "a second provision needed the tar again instead of the prefix"
    said second
fi

# 5. A cut tar that tar refuses: the provision fails, and nothing is left
# installed, so the next boot does not mistake it for a finished install.
rm -rf "$prefix"
run cut "$tmp/oracle.cut.tar"
if [[ "$(cat "$tmp/cut/status")" == 0 ]]; then
    fail "a cut tar let the provision pass"
    said cut
fi
# A partial extract may leave a directory, but never one that answers the
# pin: if it did, the next boot would believe it was installed.
if [[ -x "$prefix/sbin/mkfs.xfs" ]] &&
    "$prefix/sbin/mkfs.xfs" -V 2>/dev/null | grep -q "version $version\$"; then
    fail "a cut tar left a prefix that answers the pin; the next boot would skip the install"
fi
# And the next boot, given the whole tar, installs it.
run recovered "$tmp/oracle.full.tar"
if [[ "$(cat "$tmp/recovered/status")" == 0 ]]; then
    ok
else
    fail "a provision after a cut tar did not recover from the whole tar"
    said recovered
fi

if (( fails > 0 )); then
    echo "vm-setup-download-retry.sh: $fails check(s) failed" >&2
    exit 1
fi
echo "PASS  vm-setup.sh installs the container's xfsprogs, and its download is retried there"
