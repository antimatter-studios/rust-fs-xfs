#!/usr/bin/env bash
# Exercise the workflow's actual planner and aggregate, without a VM or fixtures.
set -euo pipefail
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
python3 - "$repo/.github/workflows/ci.yml" <<'PY'
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

import yaml

doc = yaml.safe_load(Path(sys.argv[1]).read_text())
detach = yaml.safe_load(Path(sys.argv[1]).with_name("macos-detach.yml").read_text())
events = doc.get("on", doc.get(True))
assert {"pull_request", "merge_group", "workflow_dispatch"} <= set(events)
assert not (events.get("pull_request") or {}).get("branches"), "all stack bases need PR checks"
jobs = doc["jobs"]
# Every other job is gated on the one run-pipeline answer (#743): true on
# every event but a draft pull request without the label. What the job's
# condition says beyond it is what these checks read.
RUN = "needs.run-pipeline.outputs.run == 'true'"
def without_guard(condition):
    if condition is None:
        return None
    if condition == RUN:
        return None
    prefix = f"({RUN}) && ("
    if condition.startswith(prefix) and condition.endswith(")"):
        return condition[len(prefix):-1]
    return condition
planner_step = next(s for s in jobs["changes"]["steps"] if s.get("id") == "c")
planner = planner_step["run"]
# GitHub sets every declared step variable, empty when its expression is, so
# the planner runs here with exactly the declared names and nothing inherited.
planner_env = {k: "" for k in planner_step.get("env", {})}
assert {"EVENT", "REF", "PR_BASE", "PR_HEAD", "MQ_BASE", "MQ_HEAD",
        "PUSH_BEFORE", "PUSH_AFTER"} <= set(planner_env), planner_env
aggregate = next(s for s in jobs["ci-ok"]["steps"] if "NEEDS" in s.get("env", {}))
full = set(json.loads(aggregate["env"]["FULL_JOBS"]))
assert full <= set(jobs), "the aggregate must not exempt nonexistent jobs"
# The merge queue's full validation: fixtures, the x86_64 suite, the newer
# kernel, the reference-oracle VM tier, arm64, macOS and the CLI.
assert {"fixtures", "test", "test-kernel-new", "guest-smoke",
        "test-arm64", "test-darwin", "cli"} <= full, full
assert set(jobs["ci-ok"]["needs"]) == set(jobs) - {"ci-ok"}

scripts = jobs["scripts-darwin"]
assert scripts["runs-on"] == "${{ needs.scripts-darwin-gate.outputs.runner }}"  # picked by the runner gate, as a macOS runner
# The owner's decision of 2026-12-24, carried by #790: every macOS job allows
# at least 120 minutes; a job with no timeout keeps GitHub's 360-minute default.
macos_gates = {
    name for name, job in jobs.items()
    if any("runner-gate pick macos-" in step.get("run", "")
           for step in job.get("steps", []))
}
def macos_job(job):
    runs_on = str(job.get("runs-on", ""))
    if runs_on.startswith("macos-"):
        return True
    return any(runs_on == "${{ needs.%s.outputs.runner }}" % gate
               for gate in macos_gates)
macos_jobs = {name: job for name, job in jobs.items() if macos_job(job)}
assert {"scripts-darwin", "test-darwin"} <= set(macos_jobs), macos_jobs
for name, job in macos_jobs.items():
    assert job.get("timeout-minutes", 360) >= 120, (name, job.get("timeout-minutes"))
detach_jobs = {name: job for name, job in detach["jobs"].items()
               if str(job.get("runs-on", "")).startswith("macos-")}
assert detach_jobs, "macos-detach.yml has no macOS job"
for name, job in detach_jobs.items():
    assert job.get("timeout-minutes", 360) >= 120, ("macos-detach", name, job.get("timeout-minutes"))
scripts_needs = scripts.get("needs")
scripts_needs = [scripts_needs] if isinstance(scripts_needs, str) else scripts_needs
assert not without_guard(scripts.get("if")) and set(scripts_needs) == {"run-pipeline", "scripts-darwin-gate"}, "shell guards must run on every PR without fixtures"
scripts_step = next(step for step in scripts["steps"] if step.get("id") == "scripts")
before_scripts = scripts["steps"][:scripts["steps"].index(scripts_step)]
assert any("brew install --quiet ripgrep" in step.get("run", "")
           and "scripts/tools.sh --check" in step["run"]
           for step in before_scripts), "the guards fail without rg, and the macOS image has none"
assert scripts_step["shell"] == "/bin/bash --noprofile --norc -e -o pipefail {0}"
assert 'export PATH="/bin:$PATH"' in scripts_step["run"]
assert 'test "${BASH_VERSINFO[0]}.${BASH_VERSINFO[1]}" = 3.2' in scripts_step["run"]
assert "chore test:scripts" in scripts_step["run"]
assert not scripts_step.get("if"), "the complete scripts tier must not be conditional"
assert "scripts-darwin" not in full, "the aggregate must reject skipped macOS shell guards"

# Derive every intentionally skipped job from the dependency graph. A new
# full job must be declared, and a quick job must never receive an exemption.
expected = {n for n, j in jobs.items()
            if without_guard(j.get("if")) == "needs.changes.outputs.code == 'true'"}
while True:
    expanded = set(expected)
    for name, job in jobs.items():
        needs = job.get("needs", [])
        needs = [needs] if isinstance(needs, str) else needs
        if name not in ("ci-ok", "ci-ok-gate") and set(needs) & expected:
            expanded.add(name)
    if expanded == expected:
        break
    expected = expanded
assert full == expected, (full, expected)

core = Path(sys.argv[1]).parents[2].parent / "rust-fs-core" / "scripts" / "code-changed.sh"
assert core.is_file(), f"{core} missing: run `chore siblings` first"

def plan(cwd, event, ref, **declared):
    # Only declared step variables may be set; the rest stay empty as on GitHub.
    assert set(declared) <= set(planner_env), declared
    output = Path(cwd) / "output"
    output.unlink(missing_ok=True)
    env = {k: v for k, v in os.environ.items() if k not in planner_env}
    env.update(planner_env, EVENT=event, REF=ref, GITHUB_OUTPUT=str(output), **declared)
    result = subprocess.run(["bash", "-c", planner], cwd=cwd, env=env,
                            capture_output=True, text=True)
    assert result.returncode == 0, (event, declared, result.stderr)
    return output.read_text().splitlines()

with tempfile.TemporaryDirectory() as tmp:
    for event, ref, decision in [
        # A pull request is the diff its head sha brings to its base, so it
        # runs the full pipeline; without both SHAs it cannot be diffed and
        # runs everything, which is the same answer.
        ("pull_request", "refs/pull/1/merge", "true"),
        ("merge_group", "refs/heads/gh-readonly-queue/main/pr-1", "true"),
        ("workflow_call", "refs/tags/v1.0.0", "true"),
        ("workflow_dispatch", "refs/heads/ci/oracle-red", "true"),
        ("push", "refs/heads/main", "true"),
        ("push", "refs/tags/v1.0.0", "true"),
        ("unexpected", "", "true"),
    ]:
        assert plan(tmp, event, ref) == ["code=" + decision], (event, ref)
    # A pull request no longer answers to its title: "red:" keeps only its
    # concurrency meaning (tests/scripts/test-red-runs-uncancelled.sh).

# A real change: a temporary repository with a documentation-only commit and
# a code commit on top, beside the real rust-fs-core sibling the step reads
# as ../rust-fs-core, so the planner diffs actual base and head SHAs.
with tempfile.TemporaryDirectory() as tmp:
    work = Path(tmp) / "repo"
    work.mkdir()
    (Path(tmp) / "rust-fs-core").symlink_to(core.parents[1], target_is_directory=True)
    git_env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                   GIT_AUTHOR_NAME="ci-depth", GIT_AUTHOR_EMAIL="ci-depth@invalid",
                   GIT_COMMITTER_NAME="ci-depth", GIT_COMMITTER_EMAIL="ci-depth@invalid")

    def commit(path, text):
        (work / path).parent.mkdir(parents=True, exist_ok=True)
        (work / path).write_text(text)
        for args in (["add", path], ["commit", "-qm", path]):
            subprocess.run(["git", *args], cwd=work, env=git_env, check=True)
        return subprocess.run(["git", "rev-parse", "HEAD"], cwd=work, env=git_env,
                              check=True, capture_output=True, text=True).stdout.strip()

    subprocess.run(["git", "init", "-q", str(work)], env=git_env, check=True)
    base = commit("src/lib.rs", "// base\n")
    docs = commit("README.md", "docs\n")
    code = commit("src/lib.rs", "// changed\n")
    queue = "refs/heads/gh-readonly-queue/main/pr-1"
    # The same two trees through every event that can be diffed: the merge
    # queue's group (its base_sha to its head_sha), a push to a branch
    # (before to after), and a pull request (its base to its head). So a
    # pull request runs the full pipeline unless its own diff is
    # documentation alone, and "red:" is not what decides it.
    for event, ref, before, after in [
        ("merge_group", queue, "MQ_BASE", "MQ_HEAD"),
        ("push", "refs/heads/main", "PUSH_BEFORE", "PUSH_AFTER"),
        ("pull_request", "refs/pull/1/merge", "PR_BASE", "PR_HEAD"),
    ]:
        for head, decision, paths in [
            (docs, "false", ["README.md"]),
            (code, "true", ["README.md", "src/lib.rs"]),
        ]:
            declared = {before: base, after: head}
            assert plan(work, event, ref, **declared) == ["code=" + decision], \
                (event, base, head)
            changed = (work / "changed.txt").read_text().splitlines()
            assert changed == paths, (event, head, changed)
            (work / "changed.txt").unlink()
    # Half a range, an unknown before or a branch creation is never a skip.
    for declared in [dict(MQ_BASE=base), dict(MQ_HEAD=docs)]:
        assert plan(work, "merge_group", queue, **declared) == ["code=true"], declared
    for before in ["PR_BASE", "PR_HEAD"]:
        assert plan(work, "pull_request", "refs/pull/1/merge", **{before: base}) == \
            ["code=true"], before
    for before in ["0" * 40, "f" * 40]:
        assert plan(work, "push", "refs/heads/main", PUSH_BEFORE=before,
                    PUSH_AFTER=docs) == ["code=true"], before

def verdict(code, results, run="true"):
    env = dict(os.environ, CODE=code, NEEDS=json.dumps(results),
               FULL_JOBS=json.dumps(sorted(full)), RUN=run)
    return subprocess.run(["bash", "-c", aggregate["run"]], env=env,
                          capture_output=True, text=True)

success = {n: {"result": "success"} for n in jobs["ci-ok"]["needs"]}
quick = {n: {"result": "skipped" if n in full else "success"} for n in success}
for code, results in [("true", success), ("false", quick)]:
    result = verdict(code, results)
    assert result.returncode == 0, result.stdout + result.stderr

for code in ["", "invalid"]:
    assert verdict(code, success).returncode != 0, "a missing decision must fail closed"
assert verdict("true", success, run="false").returncode != 0, \
    "a draft without run-pipeline:true must fail ci-ok, never skip it"
for name in success:
    for state in ["failure", "cancelled", "skipped"]:
        bad = dict(success)
        bad[name] = {"result": state}
        assert verdict("true", bad).returncode != 0, ("full", name, state)
        if name not in full or state != "skipped":
            bad = dict(quick)
            bad[name] = {"result": state}
            assert verdict("false", bad).returncode != 0, ("quick", name, state)
print("ci-depth: event planning, stack triggers, and aggregate failure cases passed")
PY
