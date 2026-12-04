#!/usr/bin/env bash
# io-mark.sh LABEL   one line in the job log: what was written to disk since the last mark
#
# WHAT A TIER COSTS THE RUNNER'S DISK, IN THE LOG. The x86_64 job wrote about
# 38.6 GB a run, and nothing in its log said which tier wrote it. Each call
# prints the bytes written since the previous call (and in all, since the
# first), read from the cgroup v2 `io.stat` of the cgroup this job runs in:
# every device's `wbytes`, which counts the guest's disk and the shared
# folder too, because QEMU and virtiofsd run in the job's own process tree,
# and page-cache writeback is charged to the cgroup that dirtied the page.
#
# When this process's own cgroup has no `io.stat` (the io controller is not
# enabled for it), the nearest ancestor that has one is read instead, and
# the line names it: its count includes whatever else runs under it. Where
# there is no cgroup v2 at all (a Mac), it says so. It never fails the run.
set -uo pipefail

label="${1:?usage: io-mark.sh LABEL}"
state="${IO_MARK_STATE:-tmp/io-mark.state}"

rel="$(sed -n 's/^0:://p' /proc/self/cgroup 2>/dev/null)"
if [ -z "$rel" ] && [ ! -r /proc/self/cgroup ]; then
    echo "io: $label: not measured (no cgroup v2 here)"
    exit 0
fi
dir="/sys/fs/cgroup$rel"
scope=own
while [ ! -r "$dir/io.stat" ] && [ "$dir" != /sys/fs/cgroup ]; do
    dir="$(dirname "$dir")"
    scope=ancestor
done
if [ ! -r "$dir/io.stat" ]; then
    echo "io: $label: not measured (no io.stat for this cgroup or any parent)"
    exit 0
fi

now="$(awk '{ for (i = 2; i <= NF; i++) if ($i ~ /^wbytes=/) { sub(/^wbytes=/, "", $i); s += $i } }
            END { printf "%.0f", s + 0 }' "$dir/io.stat")"

first="$now"
last="$now"
if [ -r "$state" ]; then
    read -r first last < "$state" || true
fi
mkdir -p "$(dirname "$state")"
printf '%s %s\n' "$first" "$now" > "$state"

gb() { awk -v b="$1" 'BEGIN { printf "%.2f GB", b / 1e9 }'; }
where="this job's cgroup"
[ "$scope" = ancestor ] && where="ancestor cgroup ${dir#/sys/fs/cgroup} (includes other work)"
echo "io: $label: $(gb $((now - last))) written since the last mark, $(gb $((now - first))) since the first ($where)"
