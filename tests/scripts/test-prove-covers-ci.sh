#!/usr/bin/env bash
# Keep the independently reported prove tasks in step with Linux CI.
set -euo pipefail
cd "$(dirname "$0")/../.."
python3 - <<'PY'
from pathlib import Path
import re
import shlex
import sys

import yaml


def commands(script):
    return [line.strip() for line in script.replace("\\\n", " ").splitlines()
            if line.strip() and not line.lstrip().startswith("#")]


def raw_tiers(lines):
    pattern = (r"(?:^|[;&|]\s*)(?:bash\s+)?("
               r"(?:cargo\s+(?:\+\S+\s+)?(?:build|check|clippy|doc|fmt|nextest|run|test)\b"
               r"|(?:[.\w/-]+/)?scripts/(?:check[\w-]*|test[\w-]*|tier)\.sh\b)"
               r"[^;&|]*)")
    return {" ".join(command.split())
            for line in lines for command in re.findall(pattern, line)}


tasks = yaml.safe_load(Path("chores.yml").read_text())["tasks"]
jobs = yaml.safe_load(Path(".github/workflows/ci.yml").read_text())["jobs"]
runner = "bash scripts/prove.sh "
calls = [cmd for cmd in tasks.get("prove", {}).get("cmds", [])
         if isinstance(cmd, str) and cmd.startswith(runner)]
if len(calls) != 1:
    sys.exit("prove must call the shared runner once")

args = iter(shlex.split(calls[0][len(runner):]))
excluded, listed = set(), []
for arg in args:
    if arg == "--not-covered":
        name, _, reason = next(args, "").partition(": ")
        if listed or not name or not reason.strip():
            sys.exit("prove must name its exclusions and reasons before its tiers")
        excluded.add(name)
    else:
        listed.append(arg)
unknown = set(listed) - tasks.keys()
if not listed or unknown or len(listed) != len(set(listed)):
    sys.exit(f"prove must list distinct existing tasks (unknown: {sorted(unknown)})")

# Require independent verdicts for CI tiers. Staging and testing the same CLI
# install is one tier, so resolve only that task's two component calls.
reached, local_raw = set(listed), set()
for task in listed:
    task_commands = tasks[task].get("cmds", [])
    for cmd in task_commands:
        if isinstance(cmd, dict) and "task" in cmd:
            if task == "test:staged-cli":
                reached.add(cmd["task"])
            continue
        lines = commands(cmd["cmd"] if isinstance(cmd, dict) else cmd)
        if len(task_commands) == len(lines) == 1:
            local_raw.update(raw_tiers(lines))
        if task == "test:staged-cli":
            reached.update(re.findall(r'"\{\{\.CHORE_EXE\}\}"\s+([\w:-]+)', "\n".join(lines)))

job_lines = {
    name: [line for step in job.get("steps", []) for line in commands(step.get("run", ""))]
    for name, job in jobs.items()
}
gaps = []
for name, job in jobs.items():
    lines = job_lines[name]
    labels = str(job.get("runs-on", ""))
    gate = re.search(r"needs\.([\w-]+)\.outputs\.runner", labels)
    if gate:
        labels += " " + " ".join(job_lines[gate[1]])

    if name.endswith("-gate") and any(line.startswith("runner-gate pick ") for line in lines):
        omission = "*-gate"
    elif name in {"changes", "ci-ok", "run-pipeline"} or re.search(r"\b(?:macos|windows)-", labels):
        omission = name
    else:
        omission = name if re.search(r"\blinux-arm64\b", labels) else None
        # Sibling checkout and other GitHub runner setup precede the local tiers.
        required = {task for line in lines for task in
                    re.findall(r"(?<![\w.-])chore\s+([\w:-]+)", line)} - {"siblings"}
        raw = raw_tiers(lines)
        for command in sorted((required - reached) | (raw - local_raw)):
            gaps.append(f"job {name}: prove does not run {command}")
        if not (required or raw):
            gaps.append(f"job {name}: no matching Linux tier")

    if omission and omission not in excluded:
        gaps.append(f"job {name}: list {omission!r} as --not-covered with a reason")

if gaps:
    sys.exit("\n".join(gaps))
print("PASS  prove covers the Linux CI tiers")
PY
