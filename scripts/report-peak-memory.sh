#!/usr/bin/env bash
# Report the runner job's cgroup v2 high-water mark without rounding away
# small overruns of the 4 GiB budget (#642).
set -euo pipefail

group=$(awk -F: '$1 == "0" && $2 == "" { print $3; exit }' /proc/self/cgroup)
read -r root mount < <(awk '/ - cgroup2 / { print $4, $5; exit }' /proc/self/mountinfo) || true

peak=unknown
# mountinfo escapes whitespace and backslashes. Reject escaped paths and
# parent traversal so a namespaced runner cannot report an ancestor's peak.
if [[ -n "$group" && -n "$root" && -n "$mount" &&
      "$group$root$mount" != *\\* && "$group/" != *'/../'* ]]; then
    relative=
    if [[ "$root" == / ]]; then
        relative=$group
    elif [[ "$group" == "$root" ]]; then
        relative=/
    elif [[ "$group" == "$root/"* ]]; then
        relative=${group#"$root"}
    fi
    if [[ -n "$relative" ]] &&
        read -r bytes 2>/dev/null <"$mount${relative%/}/memory.peak" &&
        [[ "$bytes" =~ ^[0-9]+$ ]]; then
        peak="$bytes bytes"
    fi
fi

printf '%s: cgroup peak memory %s\n' "$GITHUB_JOB" "$peak" | tee -a "$GITHUB_STEP_SUMMARY"
