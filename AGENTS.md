# Working in rust-fs-xfs (agent guide)

Pure-Rust XFS driver (`fs-xfs`) exposing a C ABI (`fs_xfs_*`), validated against
`xfs_db`, `xfs_repair`, `xfs_logprint`, `xfs_io` and the in-kernel XFS driver —
all of them inside one Debian guest. This file is the fast path for an agent
picking up work here, so the workflow does not have to be re-derived each time.
It points at the existing docs rather than duplicating them:

- **README** → `## What it can do`, `## Building`, `## Using it`.
- **`docs/features.md`** → every feature and its state.
- **`docs/on-disk-format.md`** → byte order, the checksum exception, self-describing
  metadata.
- **`docs/testing.md`** → the test contract, the tiers and how fixtures are made.
- **`chores.yml`** → every task named below, and what each one actually runs.
- **`.github-guard`** → what must pass before `main` takes a merge.

The section between the BEGIN/END markers below is **shared, byte-identical,
with every repository in this family**. Do not edit it here: change the
canonical copy and propagate it, or `scripts/agents-core-check.sh` will fail.
Everything after the END marker is specific to this repository.

<!-- BEGIN SHARED BLOCK: agent-core v11 sha256:11b06c3263f4733b9377a2c41afc50619d85679c0e4144cf21c4210744dc113e -->
## Claiming work

Several agents work these repositories at the same time. Before you start on
an issue, claim it, so nobody else spends a session on what you are already
doing. The lock is a **GitHub label**, because labels are shared state that
every agent can read and change without posting comments into the thread.

**Before starting.** Check, claim, then read back:

```sh
gh issue view <N> --json labels                      # holds `claimed`? pick another
gh issue edit <N> --add-label claimed --add-label claim/<session>
gh issue view <N> --json labels                      # read back and confirm
```

`<session>` is your session name — `agent-<random4>-<isodate>`, e.g.
`agent-3f7c-2026-09-22`. Create the `claim/<session>` label if it does not
exist.

**Resolving a race.** Adding a label is not compare-and-swap: two agents can
both add `claimed` and both believe they won. That is what the read-back is
for. If it shows more than one `claim/*` label, the **lexically lowest**
session keeps the issue; every other agent removes its own `claim/*` label and
picks different work. Each racer computes the same answer independently, so no
further coordination is needed.

**When you finish or stop.** Remove both labels — on merge, or the moment you
abandon the work:

```sh
gh issue edit <N> --remove-label claimed --remove-label claim/<session>
```

Delete your `claim/<session>` label from the repository at the end of your
session so they do not accumulate.

**Reclaiming a stale claim.** An agent that dies holding a claim would block an
issue forever. If `claimed` was applied more than 12 hours ago and the holder's
branch has no commits since, any agent may take it: remove the stale `claim/*`,
add your own, and say so in the issue.

**This is a convention, not a fence.** Nothing enforces it. An agent that
ignores it duplicates work; it cannot corrupt anything. Honour it anyway.

## Findings become issues before a tracking issue closes

A review, an investigation, or the work under an umbrella issue turns up
things beyond what it set out to do. File each finding as its own issue --
what was seen, where, and what would show it fixed -- and cite it in the
tracking issue **before** that issue closes. A finding left in a comment, a
pull request description or a transcript is lost when the issue that held
it closes; an open issue is where the next agent looks.

## Work in a worktree

Every working copy is a **git worktree** of an existing checkout, made with
`git worktree add`. Never `git clone` a second, unlinked copy — not for a
branch, a PR, a review, or a sibling you need at another ref:

```sh
git -C <checkout> fetch origin
git -C <checkout> worktree add <path> -b <type>/<name> origin/main   # new work
git -C <checkout> worktree add --detach <path> <tag>                 # a sibling at a pinned ref
git -C <checkout> worktree remove <path>                             # when done
```

A worktree shares the checkout's objects and remotes, and `git worktree list`
shows it to every agent on the machine, so nobody else mistakes it for
abandoned work or loses track of it. An unlinked clone copies all the history
again, is invisible to that list, and gets left behind in `/tmp` long after the
work that made it is merged. Remove your worktree when you finish.

## Skills to use

- **`dev-loop`** — the required loop for any non-trivial change: baseline the
  full suite → change → re-run (no baseline test may regress) → enhance tests →
  vet. Always run it.
- **`commit`** / **`pr`** — for grouping commits and opening pull requests.

Each repository names any further skills of its own below.

## A bug fix starts with a red

**Prove it is broken first** — a failing test — *then* fix it, *then* prove
that same test is green, *then* confirm the full baseline still passes. Never
write the fix before you have a red. A fix with no failing test to its name is
a claim, not a result. The test stays, and guards against the bug returning.

**The pattern never changes. Only where you prove it does.** Prove the red and
the green in CI, or in the test harness on a local machine when your
instructions allow it. It is the same test harness and the same tests. Running
them locally saves pipeline runs when the machine has more power than the CI
runners. Without such an instruction, use CI.

- Red and green in the harness: push the test and the fix as one commit, and
  quote the failing output in the pull request, naming the commit it ran on.
- Red and green in CI: push the test alone, let that run finish, then push the
  fix to the same branch with the test untouched, and link the run in the pull
  request.
- Either way, red and green belong to one pull request on one branch. Never
  put a fix in a second pull request, stacked or not.
- A red that fails for another reason proves nothing. Read it.

## Nothing skips

A test that cannot run **fails**, naming the task that would provide what it
needed. Never add an early return for a missing fixture, tool or VM: a skipped
test reads exactly like a passing one, and a suite that quietly declines to run
is indistinguishable from a suite that passes.

Where a tier reports skips or ignored tests, that is a gate, not a note.

## Validate against something that is not us

A driver's own readers share its interpretation of the format, so they cannot
catch a misreading: the mistake is baked into the fixture *and* the parser, and
they agree with each other while disagreeing with every real filesystem. Unit
tests over self-built fixtures prove self-consistency, not correctness.

Every structure that is parsed or written gets a cross-validation test against
an **independent oracle** — the platform's own tools, a real kernel, or a third
implementation — before it is considered done. Each repository names its
oracles below.

## Checks that guard data are never weakened

These drivers read and write real disks, and an application mounts them on
people's machines. A checker that wrongly calls a damaged volume clean, or a
test loosened until it passes, hides a defect that can destroy data nobody can
get back. So, for every agent and every contributor:

- **Never skip, disable, relax, quiet or retarget a test, gate, checker,
  floor, budget or pass/fail rule to make a run go green.** That includes
  turning a failure into a warning, narrowing what a gate accepts, dropping a
  case, lowering an executed-case floor, and raising a budget to hide a
  regression. A budget may be raised only for a run that passed everything,
  with the measurement written beside the row.
- **Never add a baseline line, expected-failure entry or ignore to make a
  disagreement disappear** unless there is an issue for it *and* evidence of
  which side is correct. "Probably harmless" is not evidence.
- **When the driver and an independent oracle disagree,** work out from the
  on-disk format and the oracle's own behaviour which side is right. If the
  driver is wrong, fix the driver: the failing test first, then the fix, the
  test untouched. If the oracle is wrong or the difference is correct, say why
  with evidence in the issue.
- **If you cannot tell which side is right, stop and report it as blocked**
  with what you tried. A blocked item is a good result; a convenient guess is
  not.
- **Changing what a gate accepts is the owner's decision,** never an
  agent's. Propose it in an issue with the numbers and leave it open.
- A change that touches a gate, a floor, a budget or a baseline says so
  plainly in its pull request, and names which of these it is.

## Output is budgeted

Test tiers run through `scripts/tier.sh`, which runs the suite **quietly**: the
whole run goes to `tmp/logs/<tier>.log`, a pass prints one verdict line naming
that log, and a failure prints the verdict, the command's status and the log's
path — `--tail N`, or `OUTPUT_BUDGET_FAIL_TAIL=N`, prints the tail for whoever
is watching. **Read the log**: a failing tier names it and does not recite it.
CI keeps the logs as an artifact, so the detail is always retrievable.

The budget caps the log, not merely what is shown, and every number in the
table was measured. A passing run that exceeds its budget by up to 10% warns.
A passing run that exceeds its budget by more than 10% **fails**.

The reader who pays most for a noisy suite is an agent that re-reads its whole
transcript on every step, and so pays for one loud run many times over. If a
tier legitimately grows, raise its row **with the measurement that justifies
it**. Do not silence output to fit, and do not route around `tier.sh`.

## Commits and branches

- Branches are `<type>/<name>`, matching the commit type: `fix/`, `feat/`,
  `ci/`, `docs/`, `chore/`, `test/`.
- A commit is a subject plus flat one-sentence bullets. Subjects are
  declarative, not imperative: "the run-end bound is checked", not "check the
  run-end bound".
- **No AI attribution and no co-author trailers**, in commits or in pull
  request descriptions.
- `main` takes **squash merges only**.
- **Bring a branch up to date before every push.** `git fetch origin`, and
  if its base has moved -- the layer below it in the stack, or `main` at the
  bottom -- rebase onto the base first, resolving any conflicts then, while
  they are small. Synced first, the run
  tests the branch close to how it will land. And a branch synced at every
  push never goes stale: each sync takes in only what landed since the last
  one, so conflicts stay few and small. Sync when you are pushing anyway; a
  push made only to bring a branch up to date buys a whole CI run and
  nothing else.
- **`main` merges through a merge queue.** A stack whose pull requests'
  own CI is green goes into the queue: `gh stack merge <stack> --yes` adds
  every layer up to the one named. Never queue a stacked pull request with
  the REST `merge-async` call: it answers "enqueued" and queues nothing. The
  queue tests each group on a temporary branch, `main` plus the queued pull
  requests in order, and squash-merges each one only when that run is green,
  so what lands is exactly the tree CI ran. That run is what "branches must be up to
  date" used to buy, at one run per group instead of one per pull request per
  merge: never update a branch only so that it can merge. Every workflow
  that gates `main` triggers on `merge_group`, or the queue never sees its
  result and nothing merges.

## One stack per repository

Every repository lands its pull requests as one stack, whether or not they
touch the same files. Conflicts are then paid for once, when a pull request
joins the stack, instead of again in the merge queue after every merge.

- **A new pull request goes on the top.** Ask
  `../rust-fs-core/scripts/stack-base.sh` (run in place; in rust-fs-core
  itself, `scripts/stack-base.sh`): it prints the head branch of the top of
  the stack, or `main` when nothing is open. Rebase onto that branch, resolve
  every conflict locally while you do, and build and lint the result before
  you push. A merge that is clean on your machine is clean in CI, so a
  conflict that reaches the queue means the base was stale or the technique
  was wrong. Then link the pull request into the stack: `gh stack link
  <stack> <pull request>`.
- **One squashed commit per layer.** Squash the branch to one commit on the
  layer below before it joins, so the layers above replay without resolving
  anything again.
- **The queue still tests every layer.** It runs the full pipeline on `main`
  plus each layer and the layers below it, and squash-merges each layer as
  its own commit, so nothing lands untested and `main` stays bisectable.
- **A red layer stops the stack.** Fix it in place, on its own branch, then
  replay every layer above it with `git rebase --update-refs` and push them
  together. Do not move a red layer to the top: the layers above were
  resolved against it. Take a layer out only when its fix cannot come soon,
  and say so on its pull request.
- **Never delete a branch a pull request is based on.** Deleting it closes
  every pull request above it, and none can be reopened while it is gone.

## Changelog entries are fragments

A pull request never edits `CHANGELOG.md`. It adds one file under
`changelog.d/`, named for its branch (`fix/run-end-bound` writes
`changelog.d/fix-run-end-bound.md`), holding one or more `### Added`,
`### Changed`, `### Fixed` (or any other) headings, each over `- ` entries.
Pull requests open at the same time then never conflict over the top of one
file. A change no consumer would notice -- tests, CI, documentation -- adds
no fragment.

A release gathers them: `../rust-fs-core/scripts/changelog-gather.sh
VERSION` writes every fragment into a dated `## [VERSION]` section of
`CHANGELOG.md` and deletes the fragments, in the release commit. An entry is
a fragment until it ships and a line of `CHANGELOG.md` after, never both.
`chore lint` runs `changelog-check.sh`: every fragment is well formed, and
`CHANGELOG.md` holds no unreleased entries of its own.

## Project rules

- **No GPL/LGPL/AGPL dependencies.** Permissive only (MIT/BSD/Apache).
  Shelling out to a copyleft CLI as a *test oracle* is fine — linking or
  copying it is not.
- **Each of these is a standalone project.** Never mention a consuming
  application in the README, the source, or CLI help.
<!-- END SHARED BLOCK: agent-core v11 -->

## Keep the features page current

`docs/features.md` lists every feature with its state, the release it
shipped in, its tracking issue and the test that checks it. **A pull
request that adds, fixes, refuses or removes behaviour records its row in
the same pull request** -- as a fragment, never as an edit to the page. A
finding that leaves something unsupported gets a row too, naming its
issue.

A pull request adds one file under `features.d/`, named for its branch
like its changelog fragment (`fix/run-end-bound` writes
`features.d/fix-run-end-bound.md`), holding one or more `## Section`
headings of the page, each over rows in that section's columns, with the
PR number under **Since** (`Unreleased (#N)`). A row whose first cell, the
Feature, matches an existing row replaces it in place; a new one is
appended to the section. `remove: KEY` deletes a row and `rename: KEY`
followed by a row replaces it under a new key, both by the exact Feature
text. One fragment writes a row: to change a row another unreleased
fragment writes, edit that fragment. Pull requests open at the same time
then never conflict over neighbouring rows of one table.

A release applies them: `../rust-fs-core/scripts/features-gather.sh
VERSION` writes every fragment into the page, turns every `Unreleased`
into the version, and deletes the fragments, in the release commit.
`chore lint` runs `features-check.sh`: every fragment applies to the page,
and the page holds no `Unreleased` row of its own. The convention is
rust-fs-core's `docs/features-fragments.md`.

## What "validate against something that is not us" cost here

The shared block states the rule. This is the bill. Three bugs shipped past a
fully green unit suite, because the fixtures and the parser shared one
misreading and agreed with each other:

| Bug | Why the unit tests missed it |
|---|---|
| Superblock magic had two bytes transposed (`0x58425346` for `0x58465342`) | Fixtures were written with the same wrong constant |
| Checksums read big-endian; XFS stores *checksums* little-endian (`~cpu_to_le32`) | Fixtures wrote them big-endian too |
| Checksum computed over the 264-byte struct, not the whole sector | Fixtures were 264 bytes |

All three died on the first comparison against `xfs_db`. Any new structure you
parse gets a cross-validation test in `tests/oracle_vm_fixtures.rs` before it is
considered done.


## Byte order

XFS is **big-endian on disk** — the only big-endian format in this crate family. Use
`from_be_bytes`, never `from_le_bytes`, never a raw struct cast. The sole exception is
checksum fields, which are little-endian; `endian::le32` exists for those and
should not be used for anything else.


## Running tests

Every tier is a chore task, and every job in `.github/workflows/ci.yml` runs those same
tasks, so a green `chore test` here is the same evidence as a green run there.

```sh
chore siblings         # ../rust-fs-core and ../fs-linux-test-harness at their pinned refs
chore tools            # what the HOST needs: ripgrep, and the VM. NOT xfsprogs
chore fixtures         # the .vm-share images, built by the kernel in the guest
chore test:unit        # no tool, no fixture, no VM — debug profile, overflow checks on
chore test:images      # reads a fixture, needs no VM
chore test:oracle      # the driver writes, xfsprogs reads back
chore test:kernel      # the driver writes, the real kernel reads back
chore test:kernel-new  # the same on the Debian 13 guest (kernel 6.12), for what 6.1 cannot mount
chore test:vm          # the whole suite compiled and run inside the guest (local; CI does not run it)
chore test:guest-smoke # the guest boots and its tooling answers (what CI's guest-smoke job runs)
chore test:scripts     # the shell tests, tests/scripts/*.sh, by glob
chore test             # all of it but test:kernel-new, exactly as CI's x86_64 job runs it
chore lint             # cargo fmt --check, clippy -D warnings and fuzz/Cargo.lock current, as CI runs them
```

A tier prints a verdict and writes everything it saw to `tmp/logs/<tier>.log`; add
`-- --verbose` to stream the run instead. Running one suite by hand still works:

```sh
./scripts/test.sh --test main -- suite::oracle_vm_fixtures:: --nocapture
```

**The release pass runs the rest, not the whole suite.** `chore test` runs each tier
in order, and its last test pass selects `scripts/test-targets.sh rest` with
`TEST_REST_AFTER_TIERS=1`: the suites the unit, oracle and kernel tiers have just
run are left out, so the pass is the fixture readers and nothing else, and every
suite still runs once. `scripts/test-targets.sh rest` without the variable is the
whole of what the oracle and kernel tiers did not run, which is what a caller with
no earlier tiers in its own run wants.

**Nothing skips.** A missing tool, fixture or VM fails the test that needed it and
names the task that provides it, and `scripts/ci-test.sh` fails any run whose output
matches a skip or that executed fewer tests than its floor.

There is no hooks installer in this repository. `./scripts/install-hooks.sh` was
removed by #165, when the guards moved outside the working tree so that no branch
checkout could rewrite the hook about to run; this file went on naming it for far
longer. The hooks come from the github-guard skill's own installer, once per clone —
`~/.claude/skills/github-guard/install.sh .`, which writes them into `.git/hooks`,
as README `## Building` says.


## The oracle VM, and why everything Linux happens inside it

`mkfs.xfs`, `xfs_db`, `xfs_repair`, `xfs_logprint` and `xfs_io` — and the loop mounts
the kernel oracles need — run in one Debian guest, on every machine. Not "on a Mac,
where they are missing": always. xfsprogs on a workstation is whatever that machine
happens to have — nothing at all on a Mac, 6.1 on Debian 12, 6.6 on Ubuntu 24.04, 6.13
if somebody built one under `~/.local` — and an oracle whose answer depends on which
machine asked is not an oracle. CI used to install xfsprogs on the runner and loop-mount
there with `sudo` while a developer got a VM, so the branch gate and a local run were
graded by two different `mkfs.xfs` and two different kernels, which is what #211 and
#212 are. There is one guest now, and `tests/test_contract.rs` fails the suite if a
test reaches a tool any other way.

The VM belongs to
[fs-linux-test-harness](https://github.com/antimatter-studios/fs-linux-test-harness),
a sibling checkout at `../fs-linux-test-harness` that `chore siblings` moves to the tag
pinned in `chores.yml`. Thirteen VM scripts of this repository's own went with it, and
every repository on a host now shares the harness's one guest. This repository configures
it in `fs-linux-test-harness.toml` and drives it through the tasks the harness supplies,
included here as `vm`:

```sh
chore vm:up            # boot, provision, and hold it up
chore vm:run -- <cmd>  # run a command as root in the guest, booting if needed
chore vm:exec -- <cmd> # the same in a VM already up — never boots one
chore vm:status        # exit 0 when it is running
chore vm:down          # halt, confirm it stopped (the next `up` is fast)
chore vm:destroy       # delete it and its disk; the next boot provisions from scratch
chore vm:provision     # re-run scripts/vm-setup.sh, changed or not
chore vm:host:check    # what this host is missing, with the command that installs it
```

`scripts/vm-setup.sh` is what the guest is provisioned with, and it is the only place
an oracle tool is installed: xfsprogs, `attr`/`acl`, a pinned xfsprogs 6.13 in its own
prefix (parent pointers arrived in 6.10 and Debian 12 ships 6.1, and everything else
keeps the distribution's `mkfs.xfs`, whose defaults the fixtures were built with), and
the Rust toolchain `chore test:vm` compiles the suite with.

Fixtures land in `.vm-share/` as `xfs-<name>.img` + `xfs-<name>.sbdump`, built by
`chore fixtures` — name sets to build only those, `chore fixtures -- log truncate`.
They are gitignored, and a missing one **fails** the test that wanted it naming that
task. It used to print a skip line and return `ok`, which is how `truncate.rs` came to
sit at 5% line coverage underneath a green oracle suite.

### Three VM traps, all paid for here

They belong to `../fs-linux-test-harness/vagrant/Vagrantfile` now — this repository's own
`tests/vagrant/debian/Vagrantfile` is gone — and
`../fs-linux-test-harness/tests/vagrantfile.sh` asserts every one of them, which is the
reason they moved rather than being re-learned by the next repository:

1. **Never set `config.notify_forwarder.enable = false`.** The plugin's `up` hook
   truncates the QEMU boot chain — the VM imports successfully and then never boots,
   printing no error at all. Either leave it enabled or don't load the plugin.
2. **`qe.virtiofs_guest_uid`/`gid` must match the box's `vagrant` user** (1001 on this
   box, not the plugin's 1000 default), or the shared folder is read-only to the guest
   and every fixture build fails with a bare permission error.
3. **`generic/debian12` is deliberately not used** — it was rebuilt upstream without its
   UEFI bootloader and no longer boots on a fresh clone. The box is `cloud-image/debian-12`.


## Adding a parsed structure

1. Derive field offsets from the format documentation. Do not trust recalled constants —
   two of the three bugs above were exactly that.
2. Where a `log2` companion field exists (`blocklog` beside `blocksize`, etc), assert
   they agree. That redundancy is the cheapest detector for a wrong offset or wrong
   byte order, and it is why XFS carries it.
3. On v5, verify both the CRC **and** the self-describing identity fields (UUID and
   owning AG). The checksum catches corrupted bits; the identity fields catch an
   intact block that came from the wrong place.
4. Add a cross-validation case to `tests/oracle_vm_fixtures.rs`, and — if the structure
   only appears under a particular mkfs option — a geometry to
   `scripts/fixture-geometries.sh`. That file is the single list: the builder
   (`scripts/guest-build-fixtures.sh`, in the guest) sources it, and
   `tests/scripts/fixture-geometries-single-copy.sh` fails if any builder grows a list
   of its own again. Two copies drifted once already (#110) — one list gained
   `nosparse` the other never built, and CI and a local run stopped meaning the same
   thing.

## What gates a merge

**One required check: `ci-ok`.** It carries `if: always()`, `needs:` every other
job in `ci.yml` — `unit`, `fixtures`, `test`, the aarch64 tiers and the guest
smoke — and fails when any of them failed, was cancelled or was **skipped**,
with one exception below. It runs no tests of its own: it is a claim about the
other jobs, so it must not pass work of its own off as theirs.

**CI does not run `chore test:vm`.** Every test it runs already runs in CI's
own jobs, so a second in-guest run repeated them; it cost 37 minutes and
26 GB written per run. A developer on a Mac runs the whole suite in the guest
themselves, and the `guest-smoke` job (`chore test:guest-smoke`,
`scripts/guest-smoke.sh`) is what notices that path rotting: it boots the
guest and checks its tools, the share, a loop device and one command's exit
status, failing and naming the check that stopped answering.

**A change to documentation alone skips the VM.** The `changes` job runs
`../rust-fs-core/scripts/code-changed.sh` over the change's paths; when every
one is documentation (`*.md`, `LICENSE*`, `.claude/**`) it says `false`, and
`fixtures` and every job after it are skipped. `ci-ok` needs `changes` and
accepts those skips then, and only then. `unit` and `semver` always run.

**Every other change runs everything, a pull request included.** A pull request
is diffed — its base sha to its head sha — exactly like the queue's group and a
push to `main`, so a change to documentation alone is the only one that skips
the VM. `red:` in a pull request's title keeps only its concurrency meaning
(the run is never cancelled while the title holds it); it is not what asks for
the full pipeline, and it no longer decides anything in `changes`.

**`main` merges through a merge queue.** A green pull request goes in with
`gh pr merge --squash`; the queue runs `ci.yml` once on `main` plus the queued
pull requests, in order (the `merge_group` event), and squash-merges each only
when that run is green. That replaces "branches must be up to date": never
rebase a branch only so it can merge. `ci.yml` has to trigger on
`merge_group`, or the queue never sees `ci-ok` and nothing lands.

`.github-guard` requires that one name and nothing else, and github-guard reads
it from the **server copy of the default branch**, never the working tree —
which is what stops a branch checkout from unprotecting `main`.

`chore check:ci-gate` holds both halves of that mechanically — every job in
`ci.yml` must appear in `ci-ok`'s `needs:`, and `.github-guard` must require
`ci-ok` and nothing else. The task runs `../rust-fs-core/scripts/ci-gate.sh` and nothing else,
so the script is what can be tested, reviewed and run without `chore` at all.
It replaced `tests/ci_aggregate_gate.rs`: that parsed a YAML file and compared
strings, exercising nothing this crate ships, and as a `cargo test` it counted
towards the executed-test floor the gate itself enforces.

`release.yml` triggers on a tag and `fuzz.yml` is dispatch plus a nightly cron,
so neither ever reports on a pull request and neither may gate. A required
context no job produces reads to GitHub as permanently *pending*, not failing.

Judging mergeability from check **conclusions** is unreliable: an in-progress
`CheckRun` reports its conclusion as an empty string, and a `StatusContext` has
no conclusion field at all. Read `mergeStateStatus` and
`statusCheckRollup.state`.

## Project rules specific to this crate

- Apple Silicon is the only target architecture for consumers of this crate; the
  crate itself is portable and CI runs on x86_64 Linux, which is fine because
  on-disk formats are endian-defined rather than host-defined.

## Never grow a shared tool to solve a problem in this repository

`chore` is a general-purpose task runner this project merely consumes; the same
goes for `github-guard` and the agent-skills hooks. If something needed here
looks like it belongs inside one of them, it does not. Solve it here, or ask
first. The tell is a release: if a shared tool needs a new version cut whose
only purpose is to unblock this project, the code is in the wrong repository.

## The shared block above is checked

`scripts/agents-core-check.sh` hashes the content between the BEGIN/END markers
and compares it against the canonical digest. Editing the block here fails that
check rather than quietly giving this repository its own rules. When the block
genuinely changes it changes everywhere: edit the canonical copy, then update
the digest in the script and in the BEGIN marker of every repository.
