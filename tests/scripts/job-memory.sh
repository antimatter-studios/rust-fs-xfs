#!/usr/bin/env bash
# scripts/job-memory.sh reports the most a job held that reclaim cannot drop,
# sampled while it ran, and fails a job over its limit or with an OOM kill
# (btrfs#855, ported here). The cgroup is a stand-in directory whose
# memory.stat this test rewrites, so the job's memory rises and falls on the
# test's terms.
#
# The second half holds ci.yml to the pair: a job that does work starts the
# sampler after its checkout and ends with the report under `if: always()`, so
# a job that failed still says what it held. The gate jobs only pick a runner
# and `ci-ok` only judges the others, so neither measures anything. Neither
# does a reusable-workflow call (`uses:` at the job level): it has no steps of
# its own to sample.
#
# The sampling half needs `setsid`, which the macOS runners do not ship. The
# macOS job that runs this file (`scripts-darwin`, under Bash 3.2) therefore
# skips it and still checks the workflow: on macOS the probe reports the
# figure as unknown, which is exactly what `report` is written to do.
#
# Both halves are proven to refuse before they are trusted: the arithmetic is
# asked for a peak over the limit and no OOM kills, and the workflow check is
# given a job that lacks the start, lacks the report, reports only on success,
# or starts the sampler before its checkout.
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fails=0
checks=0
# QUIET WHEN GREEN, like the tier it runs in: one line, and the per-check
# detail under VERBOSE=1 or `chore test:scripts -- --verbose`. A failure
# always prints, so a red run says which check refused.
ok()   { checks=$(( checks + 1 )); if [ -n "${VERBOSE:-}" ]; then echo "ok $*"; fi; return 0; }
fail() { echo "not ok $*" >&2; fails=$(( fails + 1 )); }

mkdir -p "$REPO/tmp"
sandbox="$(mktemp -d "$REPO/tmp/job-memory.XXXXXX")"
trap 'bash "$REPO/scripts/job-memory.sh" report >/dev/null 2>&1; rm -rf "$sandbox"' EXIT
cg="$sandbox/cgroup"
mkdir "$cg"
export JOB_MEMORY_STATE="$sandbox/state" JOB_MEMORY_INTERVAL=0.1
mib=1048576
stat() { # anon shmem kernel file, in MiB
    printf 'anon %d\nfile %d\nkernel %d\nshmem %d\n' $(($1 * mib)) $(($4 * mib)) $(($3 * mib)) $(($2 * mib)) >"$cg/memory.stat.new"
    mv -f "$cg/memory.stat.new" "$cg/memory.stat"
}
echo $((4096 * mib)) >"$cg/memory.max"
echo $((4096 * mib)) >"$cg/memory.peak"
printf 'low 0\nhigh 0\nmax 3\noom 0\noom_kill 0\n' >"$cg/memory.events"
jm() { bash "$REPO/scripts/job-memory.sh" "$@"; }

if command -v setsid >/dev/null 2>&1; then
    export JOB_MEMORY_CGROUP="$cg"

    # A job that rises to 2000 MiB held and falls again: the peak is reported.
    stat 100 0 10 3000
    jm start >/dev/null
    stat 1700 250 50 2000
    sleep 0.5
    stat 200 0 20 3500
    out="$(jm report)"
    status=$?
    if [ "$status" -eq 0 ]; then ok "a job under its limit passes"; else fail "status $status under the limit: $out"; fi
    case "$out" in
    *"held at most 2000 MiB (anon 1700, shmem 250, kernel 50)"*) ok "the peak sampled while it ran is reported, not what it ended on" ;;
    *) fail "expected a 2000 MiB peak, got: $out" ;;
    esac
    case "$out" in
    *"cgroup peak 4096 MiB including reclaimable page cache; 0 OOM kills, 3 times at the limit"*) ok "the cgroup's own peak and events are shown" ;;
    *) fail "expected the cgroup peak line, got: $out" ;;
    esac

    # The same two lines go on the run's summary page, when there is one.
    stat 100 0 10 3000
    jm start >/dev/null
    stat 1700 250 50 2000
    sleep 0.5
    summary="$sandbox/summary.md"
    : >"$summary"
    GITHUB_STEP_SUMMARY="$summary" jm report >/dev/null
    if grep -q "held at most 2000 MiB" "$summary" && grep -q "0 OOM kills, 3 times at the limit" "$summary"; then
        ok "the peak also goes on the run's summary page"
    else
        fail "the summary page does not carry the peak: $(cat "$summary")"
    fi
    unset GITHUB_STEP_SUMMARY

    # Over the limit fails, naming the issue.
    stat 100 0 10 0
    jm start >/dev/null
    stat 4000 200 100 0
    sleep 0.5
    out="$(jm report 2>&1)"
    status=$?
    if [ "$status" -ne 0 ] && [[ "$out" == *"over its 4096 MiB (#855)"* ]]; then
        ok "a job holding more than its limit fails"
    else
        fail "status $status over the limit: $out"
    fi

    # With no LIMIT_MIB, the cgroup's own cap is the limit: a job over it
    # fails naming that cap, and no budget is invented for a runner that
    # sets none.
    echo $((1000 * mib)) >"$cg/memory.max"
    stat 100 0 10 0
    jm start >/dev/null
    stat 2500 200 100 0
    sleep 0.5
    out="$(jm report 2>&1)"
    status=$?
    if [ "$status" -ne 0 ] && [[ "$out" == *"over its 1000 MiB"* ]]; then
        ok "with no argument the job's own cgroup cap is the limit"
    else
        fail "status $status against the cgroup cap: $out"
    fi
    echo $((4096 * mib)) >"$cg/memory.max"

    # A runner whose cgroup sets no cap is still judged by LIMIT_MIB, and the
    # line names that limit, not "none" (#642); over it still fails.
    echo max >"$cg/memory.max"
    stat 100 0 10 0
    jm start >/dev/null
    stat 1700 250 50 0
    sleep 0.5
    out="$(jm report 4096 2>&1)"
    status=$?
    if [ "$status" -eq 0 ] && [[ "$out" == *"memory: limit 4096 MiB (cgroup limit none); held at most 2000 MiB"* ]]; then
        ok "an uncapped cgroup is reported against the limit it is judged by"
    else
        fail "status $status on an uncapped cgroup with a limit: $out"
    fi
    stat 100 0 10 0
    jm start >/dev/null
    stat 4000 200 100 0
    sleep 0.5
    out="$(jm report 4096 2>&1)"
    status=$?
    if [ "$status" -ne 0 ] && [[ "$out" == *"over its 4096 MiB (#855)"* ]]; then
        ok "an uncapped cgroup over the limit it is judged by fails"
    else
        fail "status $status over the limit on an uncapped cgroup: $out"
    fi
    echo $((4096 * mib)) >"$cg/memory.max"

    # An OOM kill fails, whatever the sample.
    stat 100 0 10 0
    printf 'max 9\noom 1\noom_kill 1\n' >"$cg/memory.events"
    jm start >/dev/null
    out="$(jm report 2>&1)"
    status=$?
    if [ "$status" -ne 0 ] && [[ "$out" == *"killed for want of memory"* ]]; then
        ok "an OOM kill fails the job"
    else
        fail "status $status after an OOM kill: $out"
    fi

    # The sampler stops when the job reports.
    stat 100 0 10 0
    printf 'oom_kill 0\n' >"$cg/memory.events"
    # alive <pid> -- is that process still the sampler, rather than a zombie
    # its parent has not reaped yet or a number no live process holds? A
    # killed process answers kill -0 until it is reaped, and a reused number
    # answers for a process that is not the sampler at all, so the state
    # decides; kill -0 is the fallback for a host with no ps.
    alive() {
        local st
        if st="$(ps -o stat= -p "$1" 2>/dev/null)"; then
            st="${st// /}"
            [ -n "$st" ] && [ "${st#Z}" = "$st" ]
        else
            kill -0 "$1" 2>/dev/null
        fi
    }
    jm start >/dev/null
    pid="$(cat "$sandbox/state.pid")"
    jm report >/dev/null
    # The report stops the sampler it started. Ten seconds, not three: on CI
    # (run 48223012780) the sampler was still there 3 s after the report, on
    # a runner that was also running the clippy jobs. The wait is not what
    # makes this pass -- start's removing the previous pid from the file is
    # (run 48951861375 held a recycled pid for ten seconds) -- but a sampler
    # the report did not stop is still there after ten.
    for _ in $(seq 50); do
        alive "$pid" || break
        sleep 0.2
    done
    if alive "$pid"; then fail "the sampler $pid outlived the report"; else ok "the report stops the sampler"; fi
    unset JOB_MEMORY_CGROUP
else
    echo "skip the sampler half: this host has no setsid (macOS), so the workflow half runs alone"
fi

# No cgroup v2 figures: unknown, not over.
out="$(JOB_MEMORY_CGROUP="$sandbox/none" jm report 2>&1)"
status=$?
if [ "$status" -eq 0 ] && [[ "$out" == *"memory is unknown"* ]]; then
    ok "a runner without cgroup v2 figures passes and says so"
else
    fail "status $status without figures: $out"
fi

# --- Every job that does work carries the pair. -------------------------------
command -v python3 >/dev/null \
    || { echo "not ok python3 is required (the ci-ok verdict needs it too)" >&2; exit 1; }

# check WORKFLOW -> one line per job that does work and does not carry the
# pair, and exits 1 if there is any. No yaml module: the jobs and steps are
# read by their indentation, which is what makes this runnable on a runner
# with no python packages installed.
check() {
    python3 - "$1" <<'PY'
import re, sys

text = open(sys.argv[1]).read().splitlines()
try:
    at = text.index("jobs:")
except ValueError:
    print("no jobs:")
    sys.exit(1)

# A job is a key at exactly two spaces. A line whose comment happens to end
# in a colon is not a key, so the name is restricted to one.
jobs, name = [], None
for line in text[at + 1:]:
    m = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line)
    if m:
        name = m.group(1)
        jobs.append((name, []))
        continue
    if name is not None:
        jobs[-1][1].append(line)

# A workflow step starts at six spaces, and its continuation lines are deeper.
def steps(block):
    starts = [i for i, l in enumerate(block) if l.startswith("      - ")]
    starts.append(len(block))
    return [block[a:b] for a, b in zip(starts, starts[1:])]

def key(step, want):
    for line in step:
        m = re.match(r"^\s+(?:- )?" + want + r": (.*)$", line)
        if m:
            value = m.group(1).strip().strip("'\"")
            if value in ("|", ">", "|-", ">-"):
                return " ".join(l.strip() for l in step[step.index(line) + 1:])
            return value
    return ""

# The jobs that measure nothing: a *-gate job only picks a runner
# (`runner-gate pick`) and ci-ok only judges the others, so neither has work
# of its own to sample. A reusable-workflow call (`uses:` at the job level)
# has no steps here either.
def light(name, block):
    if name == "ci-ok" or name.endswith("-gate"):
        return True
    return not any(l.startswith("      - ") for l in block)

bad, heavy = [], 0
for name, block in jobs:
    if light(name, block):
        continue
    heavy += 1
    found = steps(block)
    checkout = [i for i, s in enumerate(found) if any("actions/checkout@" in l for l in s)]
    starts = [i for i, s in enumerate(found) if "job-memory.sh start" in key(s, "run")]
    reports = [i for i, s in enumerate(found) if "job-memory.sh report" in key(s, "run")]
    problems = []
    if len(starts) != 1:
        problems.append(f"{len(starts)} start steps, not one")
    if len(reports) != 1:
        problems.append(f"{len(reports)} report steps, not one")
    if len(starts) == 1 and len(checkout) != 1:
        problems.append("no single actions/checkout to sample after")
    if len(starts) == 1 and len(checkout) == 1 and starts[0] < checkout[0]:
        problems.append("starts the sampler before its checkout, so the script is not there")
    if len(starts) == 1 and len(reports) == 1 and starts[0] > reports[0]:
        problems.append("reports before it starts the sampler")
    # `always()` and `!cancelled()` are the same fact here: the report runs
    # after a failed step, not after the run was cancelled.
    if len(reports) == 1:
        condition = key(found[reports[0]], "if").replace("${{", "").replace("}}", "").strip()
        if condition not in ("always()", "!cancelled()"):
            problems.append("the report runs only on success, so a failed job says nothing")
    if problems:
        bad.append(f"{name} ({'; '.join(problems)})")

# The scan finds something to check: a workflow that wrapped nothing would
# otherwise pass by having no work in it.
if heavy < 10:
    print(f"only {heavy} jobs do work; the scan finds nothing to check")
    sys.exit(1)

for line in bad:
    print(line)
sys.exit(1 if bad else 0)
PY
}

WORKFLOW="$REPO/.github/workflows/ci.yml"
if out="$(check "$WORKFLOW")"; then
    ok "every job that does work starts the sampler after its checkout and reports unconditionally"
else
    fail "these jobs do not carry the pair: $out"
fi

# --- The check refuses what it exists to refuse. -----------------------------
write() {
    {
        printf 'on: pull_request\njobs:\n'
        # Ten jobs that do work, so the scan has something to check.
        for n in 1 2 3 4 5 6 7 8 9 10; do
            printf '  unit%s:\n    runs-on: ubuntu-latest\n    steps:\n' "$n"
            printf '%s\n' "$2"
            printf '      - name: chore test:unit\n        run: chore test:unit\n'
        done
        cat <<'EOF'
  reusable:
    uses: ./.github/workflows/other.yml
  unit-gate:
    runs-on: ubuntu-latest
    steps:
      - run: runner-gate pick linux-x64
  ci-ok:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
EOF
    } >"$sandbox/$1.yml"
}

write none '      - uses: actions/checkout@v4
      - name: Memory the job held
        if: always()
        run: |
          scripts/job-memory.sh report 4096'
write no-report '      - uses: actions/checkout@v4
      - name: Sample the memory the job holds
        run: scripts/job-memory.sh start'
write on-success '      - uses: actions/checkout@v4
      - name: Sample the memory the job holds
        run: scripts/job-memory.sh start
      - name: Memory the job held
        if: success()
        run: |
          scripts/job-memory.sh report 4096'
write before-checkout '      - name: Sample the memory the job holds
        run: scripts/job-memory.sh start
      - uses: actions/checkout@v4
      - name: Memory the job held
        if: always()
        run: |
          scripts/job-memory.sh report 4096'
write good '      - uses: actions/checkout@v4
      - name: Sample the memory the job holds
        run: scripts/job-memory.sh start
      - name: Memory the job held
        if: always()
        run: |
          scripts/job-memory.sh report 4096'

for shape in none no-report on-success before-checkout; do
    if check "$sandbox/$shape.yml" >/dev/null; then
        fail "a job whose pair is '$shape' is accepted"
    else
        ok "a job whose pair is '$shape' is refused"
    fi
done
if check "$sandbox/good.yml" >/dev/null; then
    ok "a job that samples after its checkout and reports under always() is accepted"
else
    fail "a job that carries the pair is accepted"
fi

if [ "$fails" -eq 0 ]; then
    echo "ok $checks checks: the sampler's arithmetic and every job's pair"
    exit 0
fi
echo "$fails failed" >&2
exit 1