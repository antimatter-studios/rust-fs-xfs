#!/usr/bin/env bash
#
# vm-setup.sh — the fs-linux-test-harness [setup] script. Runs as root
# INSIDE the VM, re-applied by the harness whenever this file changes.
#
# THE GUEST IS WHERE THE ORACLE TOOLS LIVE. Not the host: xfsprogs on a
# workstation is whatever that machine has — nothing at all on a Mac, a
# distribution build on Linux, a different version per developer — and
# the answers it gives are the evidence this suite rests on. One Debian
# guest, one version, the same answers for everyone. The runner is no
# different: CI used to install xfsprogs on the runner and loop-mount
# there with sudo, so the gate and a developer's run were judged by two
# different mkfs and two different kernels.
#
#   xfsprogs    mkfs.xfs, xfs_db, xfs_repair, xfs_logprint, xfs_io —
#               the oracle tools (tests/common/mod.rs) and the fixture
#               builders' formatter
#   attr, acl   setfattr/getfattr, setfacl/getfacl: the extended
#               attributes and ACLs the feature-matrix fixtures carry
#   fdisk       sfdisk, for the partitioned fixtures
#   util-linux  losetup and mount: the kernel oracles' loop mounts, which
#               happen here and nowhere else
#
# AND A PINNED xfsprogs 6.13, because tests/parent_exchrange_oracle.rs
# needs parent pointers and those arrived in 6.10; Debian 12 ships 6.1.
# It goes in its own prefix so every other oracle keeps the
# distribution's mkfs.xfs, whose defaults the fixtures were built with.
#
# AND WHAT A RUST BUILD NEEDS FROM THE DISTRIBUTION (curl, gcc, libc6-dev,
# pkg-config), for `chore test:vm`: the whole suite compiled and run in
# here, which is how a macOS host runs a Linux test suite at all. NOT THE
# TOOLCHAIN ITSELF: scripts/guest-suite.sh installs that through
# `../rust-fs-core/scripts/guest-rust-toolchain.sh`, rust-fs-core's one copy of the
# install, which every driver runs and which recovers from an install a
# reaper or a deadline interrupted. It cannot run from here: the harness
# ships this one file into the guest, before `test:vm` has staged the core
# sibling on the share (rust-fs-core#190).
#
# WHAT IS NOT HERE: fsstress and fsx. They are built from fstests, which
# takes minutes, and only `chore fixtures -- stress` wants them —
# scripts/guest-stress-tools.sh installs them on demand from that path.
# A provision every boot pays for is a provision that makes the whole
# suite slower for one set of fixtures nobody builds by default.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive

REPO=/repo

# The pinned build's prefix. tests/common/mod.rs names this same path, so
# THE TWO MUST AGREE; it is checked at the end of this script.
PARENT_PREFIX=/usr/local/xfsprogs-parent
PARENT_VERSION="$(cat "$REPO/scripts/oracle/xfsprogs.pin")"
# THE ARCHIVE'S SHA-256 IS NOT HERE: the download and its check are in the
# container that builds the tar (scripts/oracle/Dockerfile.xfsprogs), where
# the archive is fetched once and the guest never sees it.

# NO dpkg RECOVERY HERE: a guest whose provision was interrupted comes
# back with dpkg half way through a transaction, and the harness's
# per-boot apt-ready.sh finishes it before this script runs (v0.3.0,
# fs-linux-test-harness#33). A copy here is how the drivers' setup
# scripts drifted apart (#132); tests/ci_profile.rs refuses one.

apt-get update -qq
apt-get install -y -qq \
    xfsprogs attr acl fdisk util-linux coreutils \
    curl gcc libc6-dev pkg-config python3-yaml >/dev/null
modprobe xfs

# sed, not head: head exits after one line, mkfs.xfs gets SIGPIPE writing
# its second, and pipefail turns that into a failed setup.
mkfs.xfs -V 2>&1 | sed -n 1p
xfs_db -V 2>&1 | sed -n 1p

# Every tool a test reaches for, proved present here rather than
# discovered missing by the suite. A test never skips on a missing tool,
# so the only useful place to find one absent is the provision.
for tool in mkfs.xfs xfs_db xfs_repair xfs_logprint xfs_io mount losetup sfdisk; do
    command -v "$tool" >/dev/null ||
        { echo "vm-setup: $tool is not installed in the guest" >&2; exit 1; }
done
python3 -c 'import yaml' ||
    { echo "vm-setup: the python3 yaml module is not installed in the guest" >&2; exit 1; }

# THE PINNED xfsprogs, for parent pointers and exchange-range. COMPILED IN A
# CONTAINER, not here: a guest that compiles pays gigabytes and minutes for a
# compiler it throws away (scripts/oracle/build.sh). It is installed into its
# own prefix, so every other oracle keeps the distribution's mkfs.xfs, whose
# defaults the fixtures were built with.
if ! "$PARENT_PREFIX/sbin/mkfs.xfs" -V 2>/dev/null | grep -q "version $PARENT_VERSION\$"; then
    oracle_tar="${FLTH_ORACLE_TAR:-/repo/.oracle/xfsprogs-$PARENT_VERSION.tar}"
    [ -f "$oracle_tar" ] || {
        echo "vm-setup: $oracle_tar is not there. Build it once with" >&2
        echo "          scripts/oracle/build.sh, or pass FLTH_ORACLE_TAR." >&2
        exit 1
    }
    rm -rf "$PARENT_PREFIX"
    tar -xf "$oracle_tar" -C /
fi
"$PARENT_PREFIX/sbin/mkfs.xfs" -V

# THE PREFIX AND THE TEST MUST AGREE, and nothing else checks that they
# do: tests/common/mod.rs hands the guest this exact path.
grep -q "$PARENT_PREFIX" "$REPO/tests/common/mod.rs" ||
    { echo "vm-setup: tests/common/mod.rs no longer names $PARENT_PREFIX" >&2; exit 1; }

echo "vm-setup: the oracle tools are installed in the guest"
