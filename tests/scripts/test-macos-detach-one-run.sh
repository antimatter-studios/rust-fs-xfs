#!/usr/bin/env bash
# One pull request commit gets one macOS detach endurance run.
#
# Opening a draft with the label `run-pipeline:true` sends two events for one
# commit, `opened` and `labeled`, a second apart. macos-detach.yml had no
# concurrency group, so each queued its own hour-long macOS job and nothing
# cancelled either (#771).
#
# This replays sequences of events through the workflow's own concurrency
# settings and its own `decide` step, and counts the runs left that would do
# the endurance work:
#
#   - the events of one commit leave one, whatever the pull request's title;
#   - a newer push leaves only its own;
#   - a label that is not `run-pipeline:true` neither cancels the commit's run,
#     which would send it to the back of the macOS queue, nor adds another;
#   - a run on `main` or for the merge queue is never cancelled.
#
# The expressions are evaluated as GitHub evaluates them (&& and || return an
# operand; null reads as ''), so a reworded one is judged by what it does.
# ci.yml's settings are held by test-red-runs-uncancelled.sh.
#
#   bash tests/scripts/test-macos-detach-one-run.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

fail() { echo "FAIL  $*" >&2; exit 1; }

command -v python3 >/dev/null 2>&1 || fail "python3 is required"
python3 -c 'import yaml' 2>/dev/null ||
    fail "the python3 yaml module is required (pip install pyyaml)"

python3 - "$REPO/.github/workflows/macos-detach.yml" <<'PY' || exit 1
import itertools, os, re, subprocess, sys, yaml

PIPELINE = "run-pipeline:true"
workflow = yaml.safe_load(open(sys.argv[1]))
conc = workflow.get("concurrency")
if isinstance(conc, str):
    conc = {"group": conc}
detach = workflow["jobs"]["detach"]
if detach.get("if") != "needs.run-pipeline.outputs.run == 'true'":
    sys.exit("FAIL  the detach job is not gated on the decide step this guard runs")
if "concurrency" in detach:
    sys.exit("FAIL  the detach job has a concurrency group of its own, which this guard does not model")
decide = [s for s in workflow["jobs"]["run-pipeline"]["steps"] if s.get("id") == "decide"][0]

def lookup(ctx, path):
    for i, key in enumerate(path):
        if key == "*":
            return [lookup(item, path[i + 1:]) for item in ctx or []]
        ctx = ctx.get(key) if isinstance(ctx, dict) else None
    return ctx

def text(value):
    if value is None:
        return ""
    if isinstance(value, bool):
        return "true" if value else "false"
    return str(value)

FUNCTIONS = {
    "startsWith": lambda s, prefix: text(s).lower().startswith(text(prefix).lower()),
    "contains": lambda where, what: text(what).lower() in (
        [text(w).lower() for w in where] if isinstance(where, list) else text(where).lower()),
    "format": lambda template, *args: re.sub(
        r"\{(\d+)\}", lambda m: text(args[int(m.group(1))]), template),
}

def evaluate(expr, ctx):
    py = expr.replace("&&", " and ").replace("||", " or ")
    py = re.sub(r"!(?!=)", " not ", py)
    py = re.sub(r"\bgithub((?:\.(?:[A-Za-z_]+|\*))+)",
                lambda m: "_g(%r)" % (m.group(1)[1:].split("."),), py)
    names = dict(FUNCTIONS, __builtins__={}, _g=lambda path: lookup(ctx, path))
    return eval(py.strip(), names)

def render(template, ctx):
    if isinstance(template, bool):
        return text(template)
    return re.sub(r"\$\{\{(.*?)\}\}", lambda m: text(evaluate(m.group(1), ctx)), str(template))

run_ids = itertools.count(1001)

def start(event, action=None, head="a", label=None, labels=(PIPELINE,), draft=True,
          title="the run-end bound is checked"):
    """One run: its concurrency settings, and whether it does the work."""
    run_id = next(run_ids)
    ctx = {"workflow": workflow["name"], "event_name": event, "run_id": run_id,
           "run_number": run_id, "run_attempt": 1, "sha": head * 40,
           "ref": "refs/heads/main", "ref_name": "main", "head_ref": "", "event": {}}
    if event == "pull_request":
        ctx.update(ref="refs/pull/7/merge", ref_name="7/merge", head_ref="fix/run-end-bound")
        ctx["event"] = {"action": action, "number": 7, "pull_request": {
            "number": 7, "title": title, "draft": draft, "head": {"sha": head * 40},
            "labels": [{"name": name} for name in labels]}}
        if label is not None:
            ctx["event"]["label"] = {"name": label}
    env = dict(os.environ, GITHUB_OUTPUT="/dev/stdout", GITHUB_STEP_SUMMARY="/dev/null")
    env.update((k, render(v, ctx)) for k, v in decide.get("env", {}).items())
    out = subprocess.run(["bash", "-e", "-c", decide["run"]], env=env, check=True,
                         stdout=subprocess.PIPE, universal_newlines=True).stdout
    group, cancels = "no group: %d" % run_id, False
    if conc:
        group = render(conc["group"], ctx).lower()
        cancels = render(conc.get("cancel-in-progress", False), ctx) == "true"
    return {"name": "%s %s" % (action or event, head), "group": group,
            "cancels": cancels, "works": "run=true" in out.split()}

def left(*runs):
    """The runs doing the work once every one has started and none finished.

    A run that cancels ends every earlier one in its group. One that does not
    waits behind the running one, and replaces a run already waiting there.
    """
    alive = []
    for run in runs:
        same = [r for r in alive if r["group"] == run["group"]]
        gone = same if run["cancels"] else same[1:]
        alive = [r for r in alive if r not in gone] + [run]
    return [r["name"] for r in alive if r["works"]]

problems = []

def expect(what, got, want):
    if got != want:
        problems.append("%s: runs left are %s, not %s" % (what, got, want))

pr = "pull_request"
for title in ("the run-end bound is checked", "red: the run-end bound is checked"):
    def opened(**kw): return start(pr, "opened", title=title, **kw)
    def labeled(**kw): return start(pr, "labeled", label=PIPELINE, title=title, **kw)
    said = "titled %r, " % title
    expect(said + "opened then labeled", left(opened(), labeled()), ["labeled a"])
    expect(said + "labeled then opened", left(labeled(), opened()), ["opened a"])
    expect(said + "a newer push", left(opened(), labeled(), start(pr, "synchronize", "b", title=title)),
           ["synchronize b"])
    expect(said + "a labelled draft marked ready",
           left(opened(), start(pr, "ready_for_review", draft=False, title=title)),
           ["ready_for_review a"])
    expect(said + "converted to an unlabelled draft",
           left(opened(draft=False, labels=()), start(pr, "converted_to_draft", labels=(), title=title)), [])
    expect(said + "the pipeline label taken off a draft",
           left(opened(), start(pr, "unlabeled", label=PIPELINE, labels=(), title=title)), [])
    for action in ("labeled", "unlabeled"):
        expect(said + "another label %s" % action,
               left(opened(), start(pr, action, label="bug", labels=(PIPELINE, "bug"), title=title)),
               ["opened a"])
        expect(said + "two other labels %s while a run waits" % action,
               left(opened(), labeled(), *[start(pr, action, label=l, title=title) for l in ("bug", "docs")]),
               ["labeled a"])
for event in ("push", "merge_group"):
    expect("three %s runs" % event, left(*[start(event, head=h) for h in "abc"]),
           ["%s %s" % (event, h) for h in "abc"])
if problems:
    sys.exit("\n".join("FAIL  " + p for p in problems))
PY

echo "macOS detach: one endurance run per pull request commit; main and merge queue runs are never cancelled"
