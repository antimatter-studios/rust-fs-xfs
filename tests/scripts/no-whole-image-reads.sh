#!/usr/bin/env bash
#
# no-whole-image-reads.sh — a test never holds a disk image in memory (#606).
#
# An image here is hundreds of megabytes and libtest runs one test per CPU, so
# every copy of an image a test holds multiplies into gigabytes. Disk images
# belong on disk: memory holds what is being worked on, a block or a chunk.
# Three ways an image ends up in memory are refused:
#
# 1. A whole-file read. tests/common/image.rs reads a range, streams a digest,
#    snapshots sparsely and compares in chunks, and its `small_file` reads a
#    file whole under a 1 MiB limit. So a direct whole-file read anywhere else
#    under tests/ is refused. One is reviewed: the two streams of a guest call
#    in tests/common/mod.rs, which are captured text and not an image.
#
# 2. An in-memory block device: a type implementing BlockRead or BlockDevice
#    whose fields hold bytes (a Vec, a sector map, a byte array) instead of
#    reading through to a file. A test's volume is a
#    `fs_core::test_support::FileVolume`, a sparse file on disk; a wrapper
#    that counts or fails I/O holds the FileDevice it wraps. The few reviewed
#    below model a single structure in a few KiB, or are the crate's own
#    overlays of pending writes over a real device.
#
# 3. A whole-image Vec: a `vec![...]` sized 16 MiB or more, by a literal or by
#    a constant of that size.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
PATTERN='(^|[^[:alnum:]_])fs::read[[:space:]]*\('
REVIEWED='tests/common/mod.rs'

# Each `file:Type` here implements a block device over bytes it holds, and
# has been reviewed as small or as an overlay of writes over a real device.
REVIEWED_DEVICES='
src/check/quota_tests.rs:Device
src/cli/xfs/fs.rs:Preview
# The block chunks a preview write touches, replayed over a real device.
src/cli/xfs/fs.rs:Cut
src/directory_repair.rs:Proposed
src/group_write.rs:MemDev
src/log.rs:MemDev
src/log_recover.rs:MemDev
src/overlay.rs:Disk
src/overlay.rs:Overlay
src/overlay.rs:Writes
src/write.rs:MemDev
tests/feature_bit_contract.rs:Probe
# A sparse in-memory device whose own doc says the volume is made and
# filled thousands of times over, which on a file costs a minute of syncs
# (rust-fs-xfs#706); it holds only the blocks the test wrote.
tests/inode_log_cluster.rs:Counted
tests/fs_refusals.rs:ScratchOverlay
'

# A size of 16 MiB or more: N << 20 or N * 1024 * 1024 with N >= 16, or a
# shift of 24 or more.
BIG='(^|[^[:alnum:]_])((1[6-9]|[2-9][0-9]|[1-9][0-9]{2,})[[:space:]]*(<<[[:space:]]*20|\*[[:space:]]*1024[[:space:]]*\*[[:space:]]*1024)|<<[[:space:]]*(2[4-9]|3[0-9]))'
IMPL='impl[^{]*Block(Read|Device)[[:space:]]+for[[:space:]]+[A-Za-z_][A-Za-z0-9_]*'
HOLDS='BTreeMap|HashMap|Vec<|Box<\[u8|\[u8;'

# The Rust files under tests/ that call it, one `path:count` a line.
callers() {
    local file count
    find "$1/tests" -name '*.rs' -type f | sort | while IFS= read -r file; do
        count="$(grep -Ec "$PATTERN" "$file" || true)"
        [ "$count" = 0 ] || printf '%s:%s\n' "${file#"$1"/}" "$count"
    done
}

# The fields of struct `$2` in file `$1`, from its `struct` line to the end of
# its body.
fields() {
    awk -v name="$2" '
        !open && $0 ~ "struct[[:space:]]+" name "([^[:alnum:]_]|$)" { open = 1 }
        open { print }
        open && /(;|^[[:space:]]*})[[:space:]]*$/ && !/,[[:space:]]*$/ { exit }
    ' "$1"
}

# Every block device over bytes it holds under src/ and tests/, one
# `path:Type` a line.
memory_devices() {
    local file type
    find "$1/src" "$1/tests" -name '*.rs' -type f | sort | while IFS= read -r file; do
        grep -Eo "$IMPL" "$file" | sed -E 's/.*[[:space:]]for[[:space:]]+//' | sort -u |
            while IFS= read -r type; do
                case "$type" in Arc | Box) continue ;; esac
                if fields "$file" "$type" | grep -Eq "$HOLDS"; then
                    printf '%s:%s\n' "${file#"$1"/}" "$type"
                fi
            done
    done
}

# Every vec! of 16 MiB or more under src/ and tests/, by a literal size or a
# constant defined that large in the same file, one `path:line` a line.
whole_image_vecs() {
    local file names
    find "$1/src" "$1/tests" -name '*.rs' -type f | sort | while IFS= read -r file; do
        names="$(grep -Eo "const[[:space:]]+[A-Z_][A-Z0-9_]*[[:space:]]*:[^=]*=[^;]*$BIG" "$file" |
            sed -E 's/const[[:space:]]+([A-Z_][A-Z0-9_]*).*/\1/' | paste -sd'|' - || true)"
        grep -En "vec!\[[^];]*;[^]]*$BIG" "$file" | cut -d: -f1 |
            sed "s|^|${file#"$1"/}:|" || true
        if [ -n "$names" ]; then
            grep -En "vec!\[[^];]*;[^]]*(^|[^[:alnum:]_])($names)([^[:alnum:]_]|$)" "$file" |
                cut -d: -f1 | sed "s|^|${file#"$1"/}:|" || true
        fi
    done
}

# The guard has to be able to fail.
for line in 'let bytes = std::fs::read(&image);' 'fs::read(path)'; do
    if ! grep -Eq "$PATTERN" <<<"$line"; then
        echo "FAIL  the guard does not see a whole-file read in: $line" >&2
        exit 1
    fi
done
if grep -Eq "$PATTERN" <<<'std::fs::read_to_string(&dump)'; then
    echo "FAIL  the guard takes read_to_string for a whole-file read" >&2
    exit 1
fi
probe="$(mktemp -d)"
trap 'rm -rf "$probe"' EXIT
mkdir -p "$probe/src" "$probe/tests"
cat >"$probe/tests/sparse.rs" <<'EOF'
const BYTES: u64 = 300 * 1024 * 1024;
struct Sparse(Mutex<BTreeMap<u64, Box<[u8; SECTOR]>>>);
impl BlockRead for Sparse {}
struct Memory {
    bytes: Mutex<Vec<u8>>,
}
impl fs_core::BlockDevice for Memory {}
struct Watched {
    inner: FileDevice,
    writes: AtomicUsize,
}
impl BlockDevice for Watched {}
fn image() -> Vec<u8> {
    let whole = vec![0u8; BYTES as usize];
    let literal = vec![0u8; 64 << 20];
    let chunk = vec![0u8; 1 << 20];
    whole
}
EOF
if [ "$(memory_devices "$probe" | paste -sd' ' -)" != 'tests/sparse.rs:Memory tests/sparse.rs:Sparse' ]; then
    echo "FAIL  the guard does not see in-memory block devices, or takes a wrapper for one" >&2
    exit 1
fi
if [ "$(whole_image_vecs "$probe" | sort -u | paste -sd' ' -)" != 'tests/sparse.rs:14 tests/sparse.rs:15' ]; then
    echo "FAIL  the guard does not see whole-image vecs, or takes a 1 MiB chunk for one" >&2
    exit 1
fi

found="$(callers "$REPO")"
if [ "$found" != "$REVIEWED:1" ]; then
    echo "FAIL  whole-file reads under tests/ differ from the one reviewed ($REVIEWED, once):" >&2
    printf '%s\n' "${found:-(none)}" >&2
    echo "      read a disk image through tests/common/image.rs" >&2
    exit 1
fi

devices="$(memory_devices "$REPO" | grep -vxF -f <(printf '%s\n' $REVIEWED_DEVICES) || true)"
if [ -n "$devices" ]; then
    echo "FAIL  block devices that hold a volume in memory:" >&2
    printf '%s\n' "$devices" >&2
    echo "      keep the volume on disk: fs_core::test_support::FileVolume" >&2
    exit 1
fi

vecs="$(whole_image_vecs "$REPO" | sort -u)"
if [ -n "$vecs" ]; then
    echo "FAIL  vecs of 16 MiB or more, a whole image in memory:" >&2
    printf '%s\n' "$vecs" >&2
    echo "      keep the image on disk (FileVolume) and work a chunk at a time" >&2
    exit 1
fi
echo "PASS  no test holds a disk image in memory"
