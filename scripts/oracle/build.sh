#!/usr/bin/env bash
# build.sh — build this repository's oracle once, in a container, and export it.
#
#   scripts/oracle/build.sh            # build if the tar is not there
#   scripts/oracle/build.sh --force    # rebuild
#
# THE SAME COMMAND IN CI AND ON A WORKSTATION. The guest only unpacks what
# this writes (scripts/vm-setup.sh); `docker` is all it needs.
#
# TWO KINDS OF IMAGE, and the tar holds what the guest installs:
#   * a chroot (bcachefs): the guest's distribution differs from the build's,
#     so the whole chroot comes out of `docker export`;
#   * a prefix (xfs, ext4, erofs, exfat, squashfs): the guest is the build's
#     own distribution, so only the tree the tool was installed into comes out.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
OUT="${FLTH_ORACLE_DIR:-$REPO/.oracle}"

# "<repo>: <pin file>: <Dockerfile>: <image tag prefix>: <path in the image>"
build_image() {
    local repo="$1" pin_file="$2" dockerfile="$3" tag_prefix="$4" tree="$5"
    local pin tar name cid
    pin="$(cat "$pin_file")"
    tar="$OUT/$repo-$pin.tar"
    name="$tag_prefix:$pin"

    if [ -f "$tar" ] && [ "${force:-0}" -eq 0 ]; then
        echo "oracle: $tar is already built (--force rebuilds it)"
        return 0
    fi

    docker build --build-arg "version=$pin" \
        -t "$name" -f "$dockerfile" "$REPO" || return 1

    mkdir -p "$OUT"
    cid="$(docker create "$name")" || return 1
    rm -rf "$OUT/$repo-$pin"
    docker cp "$cid:$tree" "$OUT/$repo-$pin" || {
        docker rm -f "$cid" >/dev/null 2>&1 || true
        return 1
    }
    docker rm -f "$cid" >/dev/null
    tar -C "$OUT/$repo-$pin" -cf "$tar" .
    rm -rf "$OUT/$repo-$pin"
    echo "oracle: $tar ($(du -h "$tar" | cut -f1)) from $name"
}

force=0
for arg in "$@"; do
    case "$arg" in
        --force) force=1 ;;
        *) echo "build.sh: unknown argument '$arg'" >&2; exit 2 ;;
    esac
done

build_image xfsprogs \
    "$REPO/scripts/oracle/xfsprogs.pin" \
    "$REPO/scripts/oracle/Dockerfile.xfsprogs" \
    xfsprogs-oracle \
    /out
