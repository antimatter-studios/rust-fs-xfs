#!/usr/bin/env python3
"""Every test a cargo test log ran, by name, with its outcome.

    test-outcomes.py list LOG [OUT]      write `name<TAB>outcome`, sorted
    test-outcomes.py compare BASE NEW    list added, removed and changed tests

A count says how many tests passed, not which. Two runs with the same count
can still differ: one test lost and another gained, or a pass that became an
ignore. This list names every one, so two runs can be compared test by test.

A name is the test's target as cargo's `Running` line gives it, without the
build hash, then `::`, then libtest's test name:

    tests/kernel_readback.rs::reads_back             ok
    unittests src/lib.rs::tests::reads_a_leaf            ok
    Doc-tests crate::src/lib.rs - open (line 12)      ok

The target is part of the name because two test files may hold tests of the
same name. The outcome is libtest's word: `ok`, `FAILED` or `ignored`.

THIS REPOSITORY'S TIERS RUN WITH --nocapture, so a test's own output shares
stdout with libtest's and lands in the middle of its lines:

    replaying test the_gate_covers_every_explorer_target ... inodeok/
    test our_reader_accepts_our_own_block ... hashname agrees ...
    ok

The `test NAME ... ` part is one write and stays whole, so a name is read
wherever it starts on a line; the outcome word after it is not, so an
outcome is read from what libtest prints after every test of a target has
finished, where nothing else is running: a failed test is one named under
the closing `failures:` list, an ignored test is one whose `... ` is
followed by `ignored`, and every other test passed. Those three counts must
then equal the target's `test result:` line exactly.

`list` fails, writing nothing, when the log does not account for itself: a
target whose `running N tests` disagrees with the names found under it, a
`test result:` line that disagrees with the outcomes, a test named twice, or
a log with no tests at all. A list that quietly missed a line would hide
exactly the change it exists to show.

`compare` exits 0 only when both lists hold the same names with the same
outcomes, and prints each difference otherwise.
"""
import re
import sys

ANSI = re.compile(r"\x1b\[[0-9;]*m")
RUNNING = re.compile(r"^\s+Running (.+?)(?: \([^()]*\))?$")
DOCTESTS = re.compile(r"^\s+(Doc-tests \S+)$")
COUNT = re.compile(r"^running (\d+) tests?$")
# A Rust test name has no spaces. libtest may follow it with ` - should
# panic`, and a doc-test's is `path - item (line N)`, maybe with more after.
NAME = re.compile(r"test (\S+(?: - .+?)?) \.\.\. (.*)$")
RESULT = re.compile(
    r"^test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;")
FAILED_NAME = re.compile(r"^    (\S.*)$")


class Target:
    def __init__(self, name):
        self.name = name
        self.expected = None
        self.tests = []
        self.ignored = set()
        self.failed = set()
        self.result = None
        self.in_failures = False


def parse(path):
    targets = {}
    order = []
    target = None
    with open(path, encoding="utf-8", errors="replace") as log:
        for raw in log:
            line = ANSI.sub("", raw.rstrip("\n"))
            m = RUNNING.match(line) or DOCTESTS.match(line)
            if m:
                name = m.group(1)
                if name in targets:
                    raise SystemExit(f"test-outcomes: {path}: target ran twice: {name}")
                target = targets[name] = Target(name)
                order.append(name)
                continue
            if target is None:
                continue
            m = COUNT.match(line)
            if m and target.expected is None:
                target.expected = int(m.group(1))
                continue
            m = RESULT.match(line)
            if m:
                target.result = tuple(int(n) for n in m.groups())
                target.in_failures = False
                continue
            if line == "failures:":
                # The last `failures:` block before `test result:` lists the
                # names; an earlier one holds captured output, which a
                # --nocapture run does not have. Restart on each.
                target.in_failures = True
                target.failed = set()
                continue
            if target.in_failures:
                m = FAILED_NAME.match(line)
                if m:
                    target.failed.add(m.group(1))
                continue
            if target.result is not None:
                continue
            m = NAME.search(line)
            if m:
                target.tests.append(m.group(1))
                if m.group(2).startswith("ignored"):
                    target.ignored.add(m.group(1))

    outcomes = {}
    for name in order:
        t = targets[name]
        if t.expected is None:
            raise SystemExit(f"test-outcomes: {path}: {name} has no `running N tests` line")
        if len(t.tests) != t.expected:
            raise SystemExit(
                f"test-outcomes: {path}: {name} ran {t.expected} tests "
                f"but {len(t.tests)} were named")
        if t.expected == 0:
            continue
        if t.result is None:
            raise SystemExit(f"test-outcomes: {path}: {name} has no `test result:` line")
        # The closing list names a test without the ` - should panic` that
        # its `test ... ` line carries.
        bare = {test: test.split(" - should panic")[0] for test in t.tests}
        unknown = t.failed - set(bare.values())
        if unknown:
            raise SystemExit(
                f"test-outcomes: {path}: {name} lists a failure it never ran: {sorted(unknown)[0]}")
        for test in t.tests:
            full = f"{name}::{test}"
            if full in outcomes:
                raise SystemExit(f"test-outcomes: {path}: two outcomes for {full}")
            if bare[test] in t.failed:
                outcomes[full] = "FAILED"
            elif test in t.ignored:
                outcomes[full] = "ignored"
            else:
                outcomes[full] = "ok"
        failed = sum(1 for test in t.tests if bare[test] in t.failed)
        ignored = sum(1 for test in t.tests
                      if test in t.ignored and bare[test] not in t.failed)
        found = (len(t.tests) - failed - ignored, failed, ignored)
        if found != t.result:
            raise SystemExit(
                f"test-outcomes: {path}: {name} reports {t.result[0]} passed, "
                f"{t.result[1]} failed, {t.result[2]} ignored but the log shows "
                f"{found[0]}, {found[1]}, {found[2]}")
    if not outcomes:
        raise SystemExit(f"test-outcomes: {path}: no test outcomes found")
    return outcomes


def read_list(path):
    rows = {}
    with open(path, encoding="utf-8") as f:
        for n, line in enumerate(f, 1):
            name, sep, outcome = line.rstrip("\n").rpartition("\t")
            if not sep or not name:
                raise SystemExit(f"test-outcomes: {path}:{n}: not `name<TAB>outcome`")
            rows[name] = outcome
    return rows


def main(argv):
    if len(argv) in (2, 3) and argv[0] == "list":
        outcomes = parse(argv[1])
        text = "".join(f"{name}\t{outcomes[name]}\n" for name in sorted(outcomes))
        if len(argv) == 3:
            with open(argv[2], "w", encoding="utf-8") as out:
                out.write(text)
        else:
            sys.stdout.write(text)
        return 0
    if len(argv) == 3 and argv[0] == "compare":
        base, new = read_list(argv[1]), read_list(argv[2])
        added = sorted(set(new) - set(base))
        removed = sorted(set(base) - set(new))
        changed = sorted(n for n in set(base) & set(new) if base[n] != new[n])
        for name in added:
            print(f"added\t{name}\t{new[name]}")
        for name in removed:
            print(f"removed\t{name}\t{base[name]}")
        for name in changed:
            print(f"changed\t{name}\t{base[name]} -> {new[name]}")
        print(f"test-outcomes: {len(base)} before, {len(new)} after: "
              f"{len(added)} added, {len(removed)} removed, {len(changed)} changed")
        return 1 if added or removed or changed else 0
    print(__doc__.split("\n\n")[1], file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
