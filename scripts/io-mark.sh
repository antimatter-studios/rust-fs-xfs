#!/usr/bin/env bash
# io-mark.sh LABEL   one line in the job log: what was written to disk since the last mark
#
# WHAT A TIER COSTS THE RUNNER'S DISK, IN THE LOG. The x86_64 job wrote about
# 38.6 GB a run, and nothing in its log said which tier wrote it. Each call
# prints the bytes written since the previous call (and in all, since the
# first), read from the cgroup v2 `io.stat` of the cgroup this job runs in.
# Page-cache writeback is charged to the cgroup that dirtied the page.
#
# PHYSICAL DISKS ONLY. `io.stat` has a line for every device the cgroup's I/O
# passed through, so one write to an LVM volume on a RAID1 on two disks shows
# up on each layer. A device counts only when it has no slaves (nothing under
# it in the stack) and is not a loop, zram or nbd device, whose writes either
# land on a disk that is counted anyway or never reach one.
#
# THE GUEST IS COUNTED ONLY WHEN QEMU IS IN THIS CGROUP. A guest this job
# booted runs in its process tree; one it joined, booted by another job, runs
# elsewhere, and its disk and virtiofsd writes are not in this number. The
# line says which.
#
# When this process's own cgroup has no `io.stat` (the io controller is not
# enabled for it), the nearest ancestor that has one is read instead, and
# the line names it: its count includes whatever else runs under it. Where
# there is no cgroup v2 at all (a Mac), it says so. It never fails the run.
#
# IO_MARK_CGROUP_ROOT, IO_MARK_DEV_BLOCK and IO_MARK_PROC replace /sys/fs/cgroup,
# /sys/dev/block and /proc, for tests/scripts/io-mark.sh.
set -uo pipefail

label="${1:?usage: io-mark.sh LABEL}"
state="${IO_MARK_STATE:-tmp/io-mark.state}"
cgroot="${IO_MARK_CGROUP_ROOT:-/sys/fs/cgroup}"
devblock="${IO_MARK_DEV_BLOCK:-/sys/dev/block}"
proc="${IO_MARK_PROC:-/proc}"

if [ ! -r "$proc/self/cgroup" ]; then
    echo "io: $label: not measured (no cgroup v2 here)"
    exit 0
fi
rel="$(sed -n 's/^0:://p' "$proc/self/cgroup")"
rel="${rel%/}"
dir="$cgroot$rel"
scope=own
while [ ! -r "$dir/io.stat" ] && [ "$dir" != "$cgroot" ]; do
    dir="$(dirname "$dir")"
    scope=ancestor
done
if [ ! -r "$dir/io.stat" ]; then
    echo "io: $label: not measured (no io.stat for this cgroup or any parent)"
    exit 0
fi
measured="${dir#"$cgroot"}"
measured="${measured:-/}"

# A physical disk: no slaves under it, and not loop, zram or nbd.
physical() {
    local node="$devblock/$1" name
    [ -e "$node" ] || return 1
    name="$(basename "$(readlink -f "$node")")"
    case "$name" in loop*|zram*|nbd*) return 1 ;; esac
    [ -z "$(ls -A "$node/slaves" 2>/dev/null)" ]
}

now=0
while read -r dev fields; do
    physical "$dev" || continue
    for f in $fields; do
        case "$f" in wbytes=*) now=$((now + ${f#wbytes=})) ;; esac
    done
done < "$dir/io.stat"

first="$now"
last="$now"
if [ -r "$state" ]; then
    read -r first last < "$state" || true
fi
mkdir -p "$(dirname "$state")"
printf '%s %s\n' "$first" "$now" > "$state"

# Is QEMU in the measured cgroup (or under it)? Only then are the guest's
# writes in the number.
guest="no QEMU running"
qemu_in=""
qemu_out=""
for status in "$proc"/[0-9]*/comm; do
    [ -r "$status" ] || continue
    case "$(cat "$status" 2>/dev/null)" in qemu-system*|qemu-kvm) ;; *) continue ;; esac
    piddir="$(dirname "$status")"
    pid="$(basename "$piddir")"
    its="$(sed -n 's/^0:://p' "$piddir/cgroup" 2>/dev/null)"
    case "$its/" in
        "${measured%/}/"*) qemu_in="$qemu_in $pid" ;;
        *) qemu_out="$qemu_out $pid" ;;
    esac
done
if [ -n "$qemu_in" ] && [ -z "$qemu_out" ]; then
    guest="guest counted: QEMU pid$qemu_in in it"
elif [ -n "$qemu_out" ] && [ -z "$qemu_in" ]; then
    guest="guest NOT counted: QEMU pid$qemu_out is in another cgroup"
elif [ -n "$qemu_in" ]; then
    guest="QEMU pid$qemu_in counted, pid$qemu_out NOT (another cgroup)"
fi

gb() { awk -v b="$1" 'BEGIN { printf "%.2f GB", b / 1e9 }'; }
where="this job's cgroup $measured"
[ "$scope" = ancestor ] && where="ancestor cgroup $measured (includes other work)"
echo "io: $label: $(gb $((now - last))) written since the last mark, $(gb $((now - first))) since the first ($where, physical disks only; $guest)"
