#!/usr/bin/env bash
# Every job reports what it held: its cgroup's memory peak and the disk it
# read and wrote (#642, #700).
#
# One script does both: `scripts/job-memory.sh start` right after the
# checkout leaves a sampler behind, and `scripts/job-memory.sh report`, the
# last step with `if: always()`, prints the memory held, the cgroup's peak
# and the bytes read and written, so the reading survives a failed job --
# which is the run worth measuring.
#
# EVERY JOB THAT CHECKS THE REPOSITORY OUT, not only the ones that run tests.
# A job's cost is not predicted by its name: `fixtures` writes a 3 GiB image
# and runs no test, and a guest job is not the only one that can hold 4 GiB.
# A job that calls another workflow has no steps of its own, and a gate job
# that only picks a runner has no checkout either, so neither can run the
# scripts -- both are measured once where the work actually runs. Nor can a
# job whose only checkout is of another repository (a `repository:` key).
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
cd "$REPO"

python3 - <<'PY'
import glob, pathlib, sys, yaml
bad=[]
for path in sorted(glob.glob('.github/workflows/*.yml')):
    doc=yaml.safe_load(pathlib.Path(path).read_text())
    if not isinstance(doc, dict): continue
    for name, job in (doc.get('jobs') or {}).items():
        if 'uses' in job:
            continue
        steps=job.get('steps') or []
        # The scripts come from the checkout: without one there is nothing to run.
        if not any(str(step.get('uses','')).startswith('actions/checkout')
                   and 'repository' not in (step.get('with') or {}) for step in steps):
            continue

        text=' '.join(str(step.get('run','')) + ' ' + str(step.get('name','')) for step in steps)
        if 'job-memory.sh start' not in text:
            bad.append(f'{path} job {name}: no "Sample the memory the job holds" step')
        if 'job-memory.sh report' not in text:
            bad.append(f'{path} job {name}: no "Memory the job held" step')
print('\n'.join(bad))
sys.exit(bool(bad))
PY
