#!/usr/bin/env bash
#
# build-feature-matrix-fixtures.sh — one populated filesystem per legal
# combination of the features that change what a WRITE has to maintain.
#
# WHY THIS EXISTS. Every write fixture in this repository was formatted
# one way, so every write test had only ever exercised one feature set.
# That is how `rmapbt` went unnoticed: mkfs.xfs 6.6 turns it on by
# default, the oracle VM's older one does not, and the first CI run on a
# modern runner produced a filesystem xfs_repair called broken.
#
# A driver is correct on a filesystem or it is not, and which features
# the filesystem has is not the driver's choice. So the combinations are
# enumerated rather than sampled, and every one of them is written to.
#
# # The axes, and why these
#
# Each adds a structure that an allocation or a free has to keep in step.
# A driver that ignores one does not fail: it leaves a filesystem that
# mounts, behaves, and disagrees with xfs_repair.
#
#   finobt      a second inode B+tree holding only chunks with free
#               inodes. Creating and unlinking move chunks in and out.
#   inobtcount  block counts for those trees, kept in the AGI. Requires
#               finobt; mkfs refuses it without.
#   rmapbt      a reverse map, owner per extent. EVERY allocation and
#               free has to add or remove a record.
#   reflink     a refcount tree for shared extents. Freeing an extent
#               that another file shares must decrement rather than
#               free, so a driver that cannot tell must not free.
#
# bigtime and nrext64 change how an inode is ENCODED rather than what a
# write must maintain, and the read oracles already vary them. crc=0 (v4)
# takes none of the four, so it is one row rather than an axis.
#
# # What the answer is
#
# Not this script's business. It builds the filesystems; the kernel
# replays what the driver logged and xfs_repair says whether the result
# is sound. See tests/feature_matrix_oracle.rs.
#
#   ./scripts/build-feature-matrix-fixtures.sh
set -euo pipefail

OUT="${XFS_FIXTURE_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/.vm-share}"
SIZE="${XFS_FIXTURE_SIZE:-400M}"

# Root inside the VM or a container, sudo on a CI runner — CARRYING PATH
# AND HOME THROUGH.
#
# `sudo` replaces PATH with its own secure_path, so an xfsprogs installed
# for this user — under ~/.local/bin, or a wrapper that finds its binary
# through $HOME — is simply not there when the command runs as root, and
# the failure reads as "command not found" from a script whose output
# nobody reads until a suite fails three steps later.
#
# That is #211 (a shutdown that never happened, swallowed by `|| true`)
# and #221 (an `xfs_bmap` that was never found, so every fixture was
# built as the same case). Both were read as driver faults first.
as_root() {
    if [ "$(id -u)" -eq 0 ]; then
        "$@"
    else
        sudo env PATH="$PATH" HOME="$HOME" "$@"
    fi
}

# The matrix is reproducible only when every recipe has the same formatter.
# The guest setup owns this pinned installation; the override permits a
# hermetic negative-path test without installing Linux tools on the host.
XFSPROGS_BIN="${XFS_MATRIX_XFSPROGS_BIN:-/usr/local/xfsprogs-parent/sbin}"
export PATH="$XFSPROGS_BIN:$PATH"
for tool in mkfs.xfs xfs_info xfs_db xfs_quota xfs_repair; do
    [ -x "$XFSPROGS_BIN/$tool" ] || {
        echo "feature matrix needs pinned xfsprogs 6.13.0; run chore vm:provision" >&2
        exit 1
    }
    version="$("$XFSPROGS_BIN/$tool" -V 2>&1)"
    case "$version" in
        *"version 6.13.0") ;;
        *) echo "feature matrix: $tool must be version 6.13.0, got $version" >&2; exit 1 ;;
    esac
done

mkdir -p "$OUT"

# name:mkfs arguments. `inobtcount` only appears with `finobt=1`, which
# is the one dependency mkfs enforces.
#
# TWO GROUPS OF ROWS, and they are asking different questions.
#
# The first vary what a write must MAINTAIN -- finobt, inobtcount,
# rmapbt, reflink. Each adds a structure that an allocation or a free has
# to keep in step, and a driver that ignores one leaves a filesystem that
# mounts, behaves, and disagrees with xfs_repair.
#
# The second vary how an inode or a directory is ENCODED -- bigtime,
# nrext64, sparse inodes, and the block, inode and directory-block sizes.
# Nothing extra has to be maintained; the same fields simply live
# somewhere else or are a different width. The read oracles vary some of
# these and nothing varied them against the WRITE path, which is a gap of
# the same shape as the one that hid rmapbt: every write fixture happened
# to be formatted one way.
#
# ftype is not an axis. mkfs refuses `-n ftype=0` on v5 and requires it
# on v4, so it is not independently selectable -- the v4 row carries the
# only ftype=0 filesystem there can be.
COMBOS=(
    "v4:-m crc=0 -n ftype=0"
    "base:-m crc=1,finobt=0,inobtcount=0,rmapbt=0,reflink=0"
    "finobt:-m crc=1,finobt=1,inobtcount=0,rmapbt=0,reflink=0"
    "finobt-inobtcount:-m crc=1,finobt=1,inobtcount=1,rmapbt=0,reflink=0"
    "reflink:-m crc=1,finobt=0,inobtcount=0,rmapbt=0,reflink=1"
    "reflink-finobt:-m crc=1,finobt=1,inobtcount=0,rmapbt=0,reflink=1"
    "reflink-finobt-inobtcount:-m crc=1,finobt=1,inobtcount=1,rmapbt=0,reflink=1"
    "rmapbt:-m crc=1,finobt=0,inobtcount=0,rmapbt=1,reflink=0"
    "rmapbt-finobt:-m crc=1,finobt=1,inobtcount=0,rmapbt=1,reflink=0"
    "rmapbt-finobt-inobtcount:-m crc=1,finobt=1,inobtcount=1,rmapbt=1,reflink=0"
    "rmapbt-reflink-nofinobt:-m crc=1,finobt=0,inobtcount=0,rmapbt=1,reflink=1"
    "rmapbt-reflink:-m crc=1,finobt=1,inobtcount=0,rmapbt=1,reflink=1"
    "everything:-m crc=1,finobt=1,inobtcount=1,rmapbt=1,reflink=1"

    # --- how things are encoded, with the features held still ---------
    #
    # Timestamps as a 32-bit second/nanosecond pair rather than one
    # 64-bit count. field_layout has an arm for this that no fixture
    # reached until recently.
    "bigtime0:-m crc=1,bigtime=0"
    # 64-bit extent counts. di_nextents moves to offset 24 and the
    # fields around it shift, so every inode this driver writes is laid
    # out differently.
    "nrext64:-m crc=1 -i nrext64=1"
    "nrext64-bigtime0:-m crc=1,bigtime=0 -i nrext64=1"
    # Sparse inode chunks: the inode B+tree record grows a hole mask and
    # a count, which is a different record shape in the same tree.
    "sparse:-m crc=1 -i sparse=1"
    "nosparse:-m crc=1 -i sparse=0"
    # Block size. Every log2-derived field moves with it, and a smaller
    # block means a smaller tree root and fewer records before a split.
    "b1k:-m crc=1 -b size=1024"
    "b2k:-m crc=1 -b size=2048"
    # Inode size, which decides how much of an inode its forks get.
    "i1k:-m crc=1 -i size=1024"
    # A directory block larger than a filesystem block, so a directory
    # that leaves its inode needs several blocks rather than one.
    "dirblock8k:-m crc=1 -b size=4096 -n size=8192"
    # Case-insensitive directories. Names are hashed differently for the
    # directory index, so a driver that writes one with the ordinary hash
    # builds an index the kernel cannot look names up in.
    "ci:-m crc=1 -n version=ci"
    # Every inode in the group already used, with a reverse map to keep
    # in step. Creating here has to allocate a whole chunk, and the
    # blocks it gets are next to the chunk before them with the same
    # owner -- which is a reverse-mapping record the kernel merges.
    "fullinodes:-m crc=1,rmapbt=1,finobt=1"
    # META_UUID is set by xfs_db changing a populated v5 volume's UUID.
    "meta_uuid:-m crc=1"
    # Quotas are activated at mount; mkfs has no quota feature switch.
    "quota:-m crc=1"
    # su is bytes; sw is the number of stripe units (16/64 fs blocks).
    # Four 100 MiB AGs retain redundant superblocks and leave room for
    # the required 64 MiB log plus metadata and stripe alignment.
    "stripe:-m crc=1 -d su=64k,sw=4,agcount=4 -l size=64m"
    "sector4k:-m crc=1 -s size=4096"
)

built=0
for combo in "${COMBOS[@]}"; do
    name="${combo%%:*}"
    args="${combo#*:}"
    img="$OUT/xfsfeat-$name.img"

    rm -f "$img"
    truncate -s "$SIZE" "$img"
    # The log is not the feature under test here, except in `stripe`, which
    # carries its own -l size=64m. 16 MiB is the smallest the other rows
    # accept, and the 64 MiB default was written on every mount for nothing.
    log_args="-l size=16m"
    case " $args " in *" -l "*) log_args="" ;; esac
    # shellcheck disable=SC2086
    if ! mkfs.xfs -f $log_args $args "$img" > "$OUT/xfsfeat-$name.mkfs" 2>&1; then
        echo "feature matrix: $name rejected by pinned mkfs.xfs ($args)" >&2
        cat "$OUT/xfsfeat-$name.mkfs" >&2
        exit 1
    fi

    m=$(mktemp -d)
    mount_options=loop
    [ "$name" != quota ] || mount_options=loop,uquota
    as_root mount -o "$mount_options" "$img" "$m"

    # THE SAME TREE ON EVERY ROW, so a difference in the result is a
    # difference in the features and nothing else. Each entry exists for
    # one write operation in tests/feature_matrix_oracle.rs.
    #
    # The directory stays short form -- two entries of equal name length
    # -- because a rename inside one rewrites the inode's own fork, and a
    # rename in a block-form directory is a different operation this
    # driver refuses by name.
    as_root mkdir -p "$m/sf"
    echo one | as_root tee "$m/sf/aaaa" > /dev/null   # renamed
    echo two | as_root tee "$m/sf/bbbb" > /dev/null   # left alone, must survive
    as_root dd if=/dev/urandom of="$m/sf/data.bin" bs=4096 count=32 status=none  # truncated
    as_root touch "$m/sf/empty.bin"                   # written into
    as_root touch "$m/sf/victim"                      # unlinked
    as_root touch "$m/sf/attrs"                       # chmod/utimes

    # A SHARED EXTENT, where the filesystem allows one.
    #
    # `reflink=1` on its own only means sharing is permitted. The case
    # that can actually go wrong is an extent two files point at: freeing
    # it must decrement the refcount rather than return the blocks, and a
    # driver that cannot tell the difference would hand out blocks
    # another file is still using. A fixture with the feature enabled and
    # nothing shared does not test that at all.
    if as_root cp --reflink=always "$m/sf/data.bin" "$m/sf/shared.bin" 2>/dev/null; then
        echo "  (shared extent created: sf/shared.bin reflinks sf/data.bin)"

        # PART SHARED AND PART NOT, which is the harder case and the
        # ordinary one: overwriting the middle of a reflinked file
        # breaks the shared run in two and leaves the middle belonging to
        # this file alone. Measured -- [24,16,2] becomes [24,6,2] and
        # [34,6,2], with the middle keeping no record because a single
        # owner needs none.
        #
        # Freeing it is then three different answers in one extent: give
        # back the middle, leave the two ends with the other file.
        as_root cp --reflink=always "$m/sf/data.bin" "$m/sf/partial.bin" 2>/dev/null
        as_root dd if=/dev/urandom of="$m/sf/partial.bin" bs=4096 count=8 seek=12 \
            conv=notrunc status=none 2>/dev/null
        echo "  (partly shared file created: sf/partial.bin, middle overwritten)"
    else
        echo "  (no reflink support here; sf/shared.bin not created)"
    fi

    # A DIRECTORY ONE ENTRY SHORT OF LEAVING ITS INODE.
    #
    # Adding to it is the only operation here that ALLOCATES: the
    # directory moves into a block of its own, which has to come out of
    # free space and be recorded in the reverse map. Without this the
    # matrix never allocates for a directory at all, and the row that
    # cannot do it -- a directory block larger than a filesystem block --
    # is never asked.
    #
    # The count is found by filling until the kernel converts and
    # stepping back one, because how many entries fit depends on the
    # inode size, the name length and whether the directory carries an
    # attribute fork. The same measurement build-dirconv-fixtures.sh
    # makes, for the same reason: assuming a number here produced a test
    # that failed on a runner where it was 17 rather than 30.
    as_root mkdir -p "$m/full"
    # MIXED CASE, on purpose.
    #
    # A case-insensitive filesystem hashes names for the directory index
    # after lowering them, so for an all-lowercase name the two hashes
    # are the same value and a fixture made only of those cannot tell a
    # driver using the wrong one apart. Every name here was lowercase,
    # and the `ci` row passed without proving anything.
    for entry in Mixed UPPER CamelCase mIxEd; do as_root touch "$m/full/$entry"; done
    n=0
    while [ "$n" -lt 400 ]; do
        as_root touch "$m/full/e$n"
        as_root sync
        [ "$(as_root stat -c %b "$m/full")" != "0" ] && break
        n=$((n + 1))
    done
    if [ "$n" -ge 400 ]; then
        echo "FAILED $name — 400 entries did not overflow the inode" >&2
        as_root umount "$m"; rmdir "$m"; exit 1
    fi
    as_root rm -f "$m/full/e$n"
    as_root sync

    # DIRECTORIES IN GROUPS ABOVE THE FIRST.
    #
    # XFS puts a new directory in a different allocation group from its
    # parent, on purpose, so a tree spreads across the device. Every
    # other file here lands in group 0, and group 0 is exactly where the
    # two arithmetic bugs found this week could not show: a packed fsbno
    # and a linear block number are equal there, and differ everywhere
    # else. A fixture that never leaves the first group cannot tell the
    # two apart.
    as_root mkdir -p "$m/spread"
    for n in $(seq 1 64); do as_root mkdir -p "$m/spread/d$n"; done

    # Enough inodes that the group's chunk is neither fresh nor full, so
    # creating and unlinking move real records rather than the first and
    # only ones.
    as_root mkdir -p "$m/fill"
    for n in $(seq 1 40); do as_root touch "$m/fill/f$n"; done

    # The `fullinodes` row uses up every inode the group's one chunk
    # holds, so that creating anything has to make a new chunk. 64 to a
    # chunk, minus what the tree above already took.
    if [ "$name" = fullinodes ]; then
        as_root mkdir -p "$m/eat"
        n=0
        while [ "$n" -lt 200 ]; do
            as_root touch "$m/eat/i$n"
            n=$((n + 1))
        done
    fi

    if [ "$name" = quota ]; then
        as_root chown 1001 "$m/sf/data.bin"
        as_root sync
        as_root xfs_quota -x -c 'report -u -n' "$m" > "$OUT/xfsfeat-$name.quota"
        grep -q '1001' "$OUT/xfsfeat-$name.quota" || {
            echo 'quota fixture lacks the populated UID 1001 reference' >&2; exit 1;
        }
    fi
    sync
    # Unmounted rather than only synced: a mounted filesystem's headers
    # are a cache of what is in memory, and the tests read the image.
    as_root umount "$m"; rmdir "$m"

    postformat=none
    if [ "$name" = meta_uuid ]; then
        postformat='xfs_db -x -c uuid 22222222-2222-4222-8222-222222222222'
        as_root xfs_db -x -c 'uuid 22222222-2222-4222-8222-222222222222' "$img" \
            > "$OUT/xfsfeat-$name.uuid"
    fi

    # Evidence describes the final, cleanly unmounted image, not the
    # formatter's initial state before the kernel populated it.
    xfs_info "$img" > "$OUT/xfsfeat-$name.info"
    xfs_db -r -c 'sb 0' -c print "$img" > "$OUT/xfsfeat-$name.sbdump"
    rootino="$(xfs_db -r -c 'sb 0' -c 'p rootino' "$img" | awk '/^rootino =/ {print $3}')"
    [ -n "$rootino" ] || { echo 'missing independent root inode number' >&2; exit 1; }
    xfs_db -r -c "inode $rootino" -c print "$img" > "$OUT/xfsfeat-$name.rootdump"
    # Independent evidence is collected only from real pinned tools in the
    # guest. Hermetic script tests exercise this protocol, not its truth.
    xfs_repair -n "$img" > "$OUT/xfsfeat-$name.repair" 2>&1
    {
        printf 'fixture=%s\n' "xfsfeat-$name.img"
        printf 'recipe=mkfs.xfs -f %s %s\n' "$args" "$img"
        printf 'mount_options=%s\npostformat=%s\n' "$mount_options" "$postformat"
        mkfs.xfs -V
        xfs_info -V
        xfs_db -V
        xfs_quota -V
        xfs_repair -V
        sha256sum "$XFSPROGS_BIN/"{mkfs.xfs,xfs_info,xfs_db,xfs_quota,xfs_repair}
        uname -a
        sha256sum "$img"
        sha256sum "$OUT/xfsfeat-$name."{mkfs,info,sbdump,rootdump,repair}
    } > "$OUT/xfsfeat-$name.provenance" 2>&1

    echo "BUILT xfsfeat-$name  ($args)"
    built=$((built + 1))
done

echo
echo "$built feature-matrix fixtures in $OUT:"
ls -1 "$OUT"/xfsfeat-*.img 2>/dev/null | sed 's|.*/|  |'
