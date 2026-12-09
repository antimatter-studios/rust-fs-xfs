#!/usr/bin/env bash
# Every job reports what it held: its cgroup's memory peak and the disk it
# read and wrote (#642, #700).
#
# The sampler is a step of its own so it outlives every other step, and the
# report is guarded by !cancelled() so the reading survives a failed job --
# which is the run worth measuring. A job without them is a pipeline whose
# cost nobody can read, and a new job inherits that silently, so this fails
# rather than leaving it to be noticed.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
cd "$REPO"

bad=()
python3 - <<'PY'
import glob, pathlib, sys, yaml
bad=[]
for path in sorted(glob.glob('.github/workflows/*.yml')):
    doc=yaml.safe_load(pathlib.Path(path).read_text())
    if not isinstance(doc, dict): continue
    for name, job in (doc.get('jobs') or {}).items():
        # A job that calls another workflow has no steps of its own: the jobs
        # it runs are measured there, once, not twice.
        if 'uses' in job:
            continue
        steps=job.get('steps') or []
        text=' '.join(str(step.get('run','')) + ' ' + str(step.get('name','')) for step in steps)
        if 'job-memory.sh start' not in text:
            bad.append(f'{path} job {name}: no "Sample the memory the job holds" step')
        if 'report-peak-memory.sh' not in text:
            bad.append(f'{path} job {name}: no "Report what the job held" step')
print('\n'.join(bad))
sys.exit(bool(bad))
PY
