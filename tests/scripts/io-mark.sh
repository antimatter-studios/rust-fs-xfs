#!/usr/bin/env bash
# io-mark.sh counts physical disks once, names the cgroup it read, and says
# whether the guest's QEMU was in it. The script is rust-fs-core's, called in
# place (../rust-fs-core/scripts/io-mark.sh); this repository keeps no copy.
#
# The fixture is the stack that made the first version count every byte
# several times: an LVM volume (dm) on an md RAID1 on a disk, each with its
# own `io.stat` line carrying the same bytes, plus zram and a loop device.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
root="$(mktemp -d)"
trap 'rm -rf "$root"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

mkdir -p "$root/cg/job/vm" "$root/proc/self" "$root/proc/100" "$root/dev/block" "$root/devices"
disk() { # name major:minor slave...
    local name="$1" dev="$2"; shift 2
    mkdir -p "$root/devices/$name/slaves"
    for s in "$@"; do mkdir -p "$root/devices/$name/slaves/$s"; done
    ln -s "../../devices/$name" "$root/dev/block/$dev"
}
disk sda 8:0
disk sdb 8:16
disk md0 9:0 sda sdb
disk dm-10 253:10 md0
disk zram0 254:0
disk loop0 7:0

stat() { # sda sdb md0 dm-10 (in GB)
    cat > "$root/cg/job/io.stat" <<EOF
8:0 rbytes=1 wbytes=$1000000000 rios=1 wios=1 dbytes=0 dios=0
8:16 rbytes=1 wbytes=$2000000000 rios=1 wios=1 dbytes=0 dios=0
9:0 rbytes=1 wbytes=$3000000000 rios=1 wios=1 dbytes=0 dios=0
253:10 rbytes=1 wbytes=$4000000000 rios=1 wios=1 dbytes=0 dios=0
254:0 rbytes=1 wbytes=9000000000 rios=1 wios=1 dbytes=0 dios=0
7:0 rbytes=1 wbytes=9000000000 rios=1 wios=1 dbytes=0 dios=0
EOF
}

echo "0::/job" > "$root/proc/self/cgroup"
echo "qemu-system-x86_64" > "$root/proc/100/comm"
echo "0::/job/vm" > "$root/proc/100/cgroup"

mark() {
    IO_MARK_CGROUP_ROOT="$root/cg" IO_MARK_DEV_BLOCK="$root/dev/block" \
        IO_MARK_PROC="$root/proc" IO_MARK_STATE="$root/state" \
        bash "$REPO/../rust-fs-core/scripts/io-mark.sh" "$1"
}

stat 1 1 2 2
out="$(mark first)"
case "$out" in *"0.00 GB written since the last mark"*) ;; *) fail "first mark: $out" ;; esac
case "$out" in *"this job's cgroup /job,"*) ;; *) fail "cgroup not named: $out" ;; esac
case "$out" in *"guest counted: QEMU pid 100 in it"*) ;; *) fail "QEMU in the cgroup: $out" ;; esac

# 3 GB more on sda and 1 GB on sdb; md0 and dm-10 carry the same bytes
# again, and zram and loop are unchanged. Only the 4 GB on the disks count.
stat 4 2 6 6
out="$(mark second)"
case "$out" in *"4.00 GB written since the last mark, 4.00 GB since the first"*) ;;
    *) fail "stacked devices counted more than once: $out" ;; esac

stat 5 2 7 7
out="$(mark third)"
case "$out" in *"1.00 GB written since the last mark, 5.00 GB since the first"*) ;;
    *) fail "third mark: $out" ;; esac

# A joined guest: QEMU elsewhere is said not to be counted.
echo "0::/other/vm" > "$root/proc/100/cgroup"
out="$(mark joined)"
case "$out" in *"guest NOT counted: QEMU pid 100 is in another cgroup"*) ;;
    *) fail "QEMU outside the cgroup: $out" ;; esac

# No io.stat below the root: the fallback names the root as "/".
mv "$root/cg/job/io.stat" "$root/cg/io.stat"
rm -f "$root/state"
out="$(mark root)"
case "$out" in *"ancestor cgroup / (includes other work"*) ;; *) fail "root not named: $out" ;; esac

# THE MACHINE'S I/O PRESSURE, BESIDE THE BYTES. A runner whose disks are busy
# with other work slows a tier that writes no more than usual (#779), so each
# mark after the first says how long the tier took, how many writes a second
# it got, and what share of that time the whole machine stalled on I/O.
pressure() { # uptime-seconds some-us full-us writes-on-sda
    echo "$1 999.00" > "$root/proc/uptime"
    mkdir -p "$root/proc/pressure"
    printf 'some avg10=0.00 avg60=0.00 avg300=0.00 total=%s\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=%s\n' \
        "$2" "$3" > "$root/proc/pressure/io"
    echo "8:0 rbytes=1 wbytes=1000000000 rios=1 wios=$4 dbytes=0 dios=0
9:0 rbytes=1 wbytes=1000000000 rios=1 wios=$4 dbytes=0 dios=0" > "$root/cg/io.stat"
}
rm -f "$root/state"
pressure 1000.50 5000000 1000000 100
mark start > /dev/null
pressure 1200.50 91000000 73000000 8100
out="$(mark slow)"
case "$out" in *"io: slow: took 200 s, 40.0 write requests/s; the whole machine stalled on I/O: some 43%, full 36% of that time"*) ;;
    *) fail "the machine's I/O pressure since the last mark: $out" ;; esac

# Only the time since the last mark counts, not the time since the first.
pressure 1300.50 91000000 73000000 8100
out="$(mark calm)"
case "$out" in *"io: calm: took 100 s, 0.0 write requests/s; the whole machine stalled on I/O: some 0%, full 0% of that time"*) ;;
    *) fail "a calm tier after a slow one: $out" ;; esac

# A kernel without pressure figures says so and still passes.
rm "$root/proc/pressure/io"
out="$(mark none)"
case "$out" in *"I/O pressure not measured"*) ;; *) fail "no pressure file: $out" ;; esac

# A run stopped by its time limit is the one that needs the figure most.
awk '/^  test:native:/ { t = 1; next } t && /^  [a-z]/ { exit } t && /^    on_timeout:/ { o = 1; next }
     o && /^    [a-z#]/ { exit } o' "$REPO/chores.yml" | grep -q '\.\./rust-fs-core/scripts/io-mark.sh' ||
    fail "test:native's on_timeout does not mark the tier it stopped"

# Adoption: the script and its test are rust-fs-core's, and every call in
# chores.yml runs core's copy in place.
[ ! -e "$REPO/scripts/io-mark.sh" ] || fail "scripts/io-mark.sh is a local copy of rust-fs-core's"
mentions="$(grep -nE 'scripts/io-mark\.sh' "$REPO/chores.yml" |
    grep -vE '^[0-9]+:[[:space:]]*#' || true)"
bare="$(grep -v 'rust-fs-core/scripts/io-mark\.sh' <<<"$mentions" || true)"
[ -z "$bare" ] || fail "chores.yml runs a local io-mark.sh instead of core's: $bare"
calls="$(grep -c 'rust-fs-core/scripts/io-mark\.sh' <<<"$mentions" || true)"
[ "$calls" -ge 8 ] || fail "chores.yml calls core's io-mark.sh only $calls times"

echo "io-mark: ok"
