//! Every suite that reads `.vm-share`, runs an oracle tool or asks the
//! kernel is in a tier, and every tier runs through `scripts/ci-test.sh`
//! (#104, #105, #106, #108).
//!
//! A fixture-gated suite that nothing runs passes on every run without
//! reading an image. Fifteen suites were in that state, among them the C
//! ABI's and the directory parser's oracles, and nothing said so: each
//! was noticed by reading the workflow by hand.
//!
//! # What changed, and why this test did too
//!
//! The list used to live in `.github/workflows/ci.yml` — thirty-two
//! suite names in a `for suite in ...` loop — and this test read the
//! workflows for the literal shape `ci-test.sh --test <suite>` to decide
//! which suites were covered. A suite was in the gate because somebody
//! had typed its name there, and this test existed to notice when
//! somebody had not.
//!
//! The tiers replace the list. `scripts/test-targets.sh` derives each
//! tier from what a test file CALLS, so a new suite is in a tier the
//! moment it reaches a fixture, a tool or the kernel, and there is
//! nothing to forget. What is left to check is that the derivation
//! covers everything and that every tier is still gated:
//!
//!   1. every suite that reaches a fixture, a tool or the kernel is
//!      selected by exactly one of `images`, `oracle`, `kernel`, and
//!      never by `unit`;
//!   2. every suite is selected by exactly one tier, so `chore test`
//!      runs each one and none twice within a tier;
//!   3. every tier runs through `scripts/ci-test.sh`, which fails a run
//!      that printed a skip or executed fewer tests than its floor;
//!   4. the release pass of `test:native` runs what the tiers before it
//!      did not and nothing else, so `chore test` still runs each suite
//!      once now that the pass is no longer the whole suite.
//!
//! The third is the one that carries the old guarantee: a tier that
//! stopped going through the script would take its whole set of suites
//! out of the skip gate at once, which is the same defect as a suite
//! left out of the list, only bigger.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

const TIERS: [&str; 6] = ["unit", "images", "stress", "oracle", "kernel", "kernel-new"];

/// The suites `scripts/test-targets.sh` puts in `tier`.
fn tier_members(tier: &str) -> BTreeSet<String> {
    let script = manifest_dir().join("scripts").join("test-targets.sh");
    let out = Command::new("bash")
        .arg(&script)
        .arg(tier)
        // THE REST TIER HAS TWO MEANINGS and this test wants the plain one
        // (#723). A TEST_REST_AFTER_TIERS exported in the developer's shell
        // would otherwise narrow a selection this file is asserting a
        // partition over, and the failure would name the wrong thing.
        .env_remove("TEST_REST_AFTER_TIERS")
        .current_dir(manifest_dir())
        .output()
        .unwrap_or_else(|e| panic!("cannot run {}: {e}", script.display()));
    assert!(
        out.status.success(),
        "{} {tier} exited {:?}:\n{}",
        script.display(),
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let (targets, filters) = text.split_once("\n--\n").expect("libtest separator");
    let module_name = |filter: &str| {
        filter
            .strip_prefix("suite::")
            .and_then(|name| name.strip_suffix("::"))
            .expect("tier filter must name a suite module")
            .to_string()
    };
    let mut members = BTreeSet::new();
    if targets.lines().any(|arg| arg == "--lib") {
        members = all_suites();
        for name in ["fuzz_decoders", "realtime_bounds"] {
            if !targets.lines().any(|arg| arg == name) {
                members.remove(name);
            }
        }
        let filters: Vec<_> = filters.split_whitespace().collect();
        for pair in filters.chunks(2) {
            assert_eq!(pair[0], "--skip");
            assert!(members.remove(&module_name(pair[1])));
        }
    } else {
        members.extend(filters.split_whitespace().map(module_name));
    }
    members
}

/// The suites one `scripts/test-targets.sh` line selects: a per-file
/// `--test NAME`, or, for the one program, the `suite::NAME::` filters
/// after its `--`.
fn selected_suites(text: &str) -> BTreeSet<String> {
    let (targets, filters) = text.split_once("\n--\n").unwrap_or((text, ""));
    let mut names = BTreeSet::new();
    let mut words = targets.split_whitespace();
    while let Some(word) = words.next() {
        if word == "--test" {
            let name = words.next().expect("--test with no name");
            // The one program is `suite::<name>::` in the filters; its own
            // target is not a suite.
            if name != "main" {
                names.insert(name.to_string());
            }
        }
    }
    for filter in filters.split_whitespace() {
        if let Some(name) = filter
            .strip_prefix("suite::")
            .and_then(|n| n.strip_suffix("::"))
        {
            names.insert(name.to_string());
        }
    }
    names
}

/// The suites the release pass of `test:native` selects: `rest` with
/// `TEST_REST_AFTER_TIERS=1`, exactly as `chores.yml` invokes it.
fn rest_after_tiers_members() -> BTreeSet<String> {
    let script = manifest_dir().join("scripts").join("test-targets.sh");
    let out = Command::new("bash")
        .arg(&script)
        .arg("rest")
        .env("TEST_REST_AFTER_TIERS", "1")
        .current_dir(manifest_dir())
        .output()
        .unwrap_or_else(|e| panic!("cannot run {}: {e}", script.display()));
    assert!(
        out.status.success(),
        "{} rest exited {:?}:\n{}",
        script.display(),
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    selected_suites(&String::from_utf8_lossy(&out.stdout))
}

/// Every integration suite in `tests/`.
fn all_suites() -> BTreeSet<String> {
    std::fs::read_dir(manifest_dir().join("tests"))
        .expect("read tests/")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "rs"))
        .map(|path| path.file_stem().unwrap().to_string_lossy().into_owned())
        .filter(|name| name != "main")
        .collect()
}

/// The suites whose source reaches a fixture, an oracle tool or the
/// kernel — read here the same way `scripts/test-targets.sh` reads them,
/// so that a suite the script's patterns miss fails this test rather
/// than landing silently in the unit tier.
fn suites_that_need_the_guest_or_a_fixture(tests: &Path) -> BTreeSet<String> {
    // THE SAME LIST scripts/test-targets.sh matches on, and it has to
    // stay the same list. When the fixture-absence skips were removed,
    // three suites stopped naming `.vm-share` at all — the lookup each
    // had written by hand became one call to the shared helper — and a
    // scan that knew only the old spelling let them fall into the unit
    // tier, which CI runs on a runner with no fixtures.
    const REACHES: [&str; 9] = [
        "fixture(",
        "fixtures_matching(",
        ".vm-share",
        "share()",
        "oracle(",
        "assert_xfs_repair_clean(",
        "kernel_run(",
        "guest_script(",
        "parent_oracle(",
    ];
    std::fs::read_dir(tests)
        .expect("read tests/")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "rs"))
        .filter(|path| {
            let source = std::fs::read_to_string(path).expect("read suite");
            // COMMENT LINES DROPPED FIRST, exactly as
            // scripts/test-targets.sh drops them. A suite that explains
            // the patterns in prose — this one, and
            // tests/test_contract.rs — is not a suite that uses them,
            // and a scan that cannot tell the two apart would report
            // every meta-test as needing a VM it never speaks to.
            let code: String = source
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            REACHES.iter().any(|needle| code.contains(needle))
        })
        .map(|path| path.file_stem().unwrap().to_string_lossy().into_owned())
        // This file names those patterns in a constant without calling
        // any of them.
        .filter(|name| name != "every_fixture_suite_is_run_gated")
        .collect()
}

#[test]
fn every_suite_is_in_exactly_one_tier() {
    let members: BTreeMap<&str, BTreeSet<String>> =
        TIERS.iter().map(|t| (*t, tier_members(t))).collect();
    let suites = all_suites();
    let cargo = include_str!("../Cargo.toml");
    assert!(
        cargo.lines().any(|line| line.trim() == "autotests = false"),
        "Cargo.toml must set autotests = false so tests/*.rs build as one program"
    );
    let mut targets: BTreeMap<String, (String, bool)> = BTreeMap::new();
    let mut current: Option<(String, String, bool)> = None;
    let mut reason = false;
    for line in cargo.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            if !trimmed.trim_start_matches('#').trim().is_empty() {
                reason = true;
            }
            continue;
        }
        if trimmed.starts_with('[') {
            if let Some((name, path, has_reason)) = current.take() {
                if !name.is_empty() {
                    targets.insert(name, (path, has_reason));
                }
            }
            if trimmed == "[[test]]" {
                current = Some((String::new(), String::new(), reason));
            }
            reason = false;
            continue;
        }
        if let Some((name, path, _)) = current.as_mut() {
            for (key, slot) in [("name", &mut *name), ("path", &mut *path)] {
                if let Some(rest) = trimmed.strip_prefix(key) {
                    if let Some(value) = rest.trim_start().strip_prefix('=') {
                        *slot = value.trim().trim_matches('"').to_string();
                    }
                }
            }
        }
        reason = false;
    }
    if let Some((name, path, has_reason)) = current.take() {
        if !name.is_empty() {
            targets.insert(name, (path, has_reason));
        }
    }
    let (main_path, _) = targets
        .remove("main")
        .expect("Cargo.toml must declare the tests/main.rs test target");
    assert_eq!(main_path, "tests/main.rs");
    let exceptions: BTreeSet<String> = targets.keys().cloned().collect();
    assert_eq!(
        exceptions,
        BTreeSet::from(["fuzz_decoders".to_string(), "realtime_bounds".to_string()]),
        "only explicitly listed [[test]] exceptions may build separately"
    );
    for (name, (path, has_reason)) in &targets {
        assert_eq!(path, &format!("tests/{name}.rs"));
        assert!(
            *has_reason,
            "{name} is a [[test]] exception with no reason comment above it"
        );
    }

    let registered: BTreeSet<_> = include_str!("main.rs")
        .lines()
        .filter_map(|line| line.strip_prefix("    mod ")?.strip_suffix(';'))
        .map(str::to_string)
        .chain(exceptions)
        .collect();
    assert_eq!(
        registered, suites,
        "every suite must be registered in Cargo"
    );
    assert!(
        suites.len() > 40,
        "the scan found {} suites; it is reading the wrong place",
        suites.len()
    );

    let mut wrong = Vec::new();
    for suite in &suites {
        let in_tiers: Vec<&str> = TIERS
            .iter()
            .copied()
            .filter(|t| members[t].contains(suite))
            .collect();
        if in_tiers.len() != 1 {
            wrong.push(format!("{suite}: {in_tiers:?}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "these suites are in no tier, or in more than one, so `chore test` either \
         never runs them or runs them twice. The tiers come from \
         scripts/test-targets.sh and must partition tests/*.rs:\n{}",
        wrong.join("\n")
    );
}

/// THE RELEASE PASS RUNS ONLY WHAT THE TIERS BEFORE IT DID NOT (#723).
///
/// `test:native` runs the unit tier, then the oracle and kernel tiers, and
/// then a pass of its own over `scripts/test-targets.sh rest` with
/// `TEST_REST_AFTER_TIERS=1`. Two properties have to hold, and each
/// fails silently:
///
///   1. no suite a tier before it ran is in that selection. A suite run
///      twice is this job's cost and not its coverage: the x86_64 job paid
///      about 20 of its 55 minutes for the oracle and kernel half of it
///      once already (#437), and a third run of every unit suite after the
///      `unit` job and this task's own debug run is the same waste.
///   2. nothing is left out. `rest` is derived from the same patterns
///      the tiers are, so a suite in no tier would be run by this pass
///      and nowhere else -- and a pass that selected nothing is a green
///      run that proved nothing, which the floor alone cannot see if the
///      suites it lost were also the ones that no longer exist.
///
/// So the selection is asserted EQUAL to the `images` tier, which is the
/// one tier of the four that `test:native` does not run before this
/// pass, and the tiers plus this pass are asserted to cover `tests/`.
#[test]
fn the_release_pass_runs_only_what_the_tiers_before_it_did_not() {
    let release = rest_after_tiers_members();
    assert!(
        !release.is_empty(),
        "scripts/test-targets.sh selects nothing with TEST_REST_AFTER_TIERS=1, \
         so `test:native`'s release pass runs no test and the floor it reports \
         is a count of zero -- this test's assertion below would pass over \
         nothing"
    );

    // The tiers `test:native` runs before its release pass, plus the two
    // that `chore test` does not run there at all: a suite in either of
    // those is still one this pass must not run.
    let mut already: BTreeSet<String> = BTreeSet::new();
    for tier in ["unit", "oracle", "kernel", "kernel-new", "stress"] {
        already.extend(tier_members(tier));
    }
    let twice: Vec<&String> = release.iter().filter(|s| already.contains(*s)).collect();
    assert!(
        twice.is_empty(),
        "these suites are in the release pass of `chore test:native` and in a \
         tier that has already run in the same invocation, so they run twice. \
         `test:native` sets TEST_REST_AFTER_TIERS=1 for exactly this, and \
         scripts/test-targets.sh derives it from the tiers' own patterns: \
         {twice:?}"
    );

    let images = tier_members("images");
    assert_eq!(
        release, images,
        "the release pass of `test:native` is not the `images` tier. It is \
         meant to be what no tier before it runs -- the fixture readers -- and \
         a difference here is either a suite that no tier runs (in the release \
         pass alone) or one that has already run (in neither)"
    );

    let suites = all_suites();
    let missing: Vec<&String> = suites
        .iter()
        .filter(|s| !already.contains(*s) && !release.contains(*s))
        .collect();
    assert!(
        missing.is_empty(),
        "these suites are in tests/ and in no tier and in no release pass, so \
         `chore test` never runs them: {missing:?}"
    );
}

#[test]
fn no_suite_that_needs_the_guest_or_a_fixture_is_in_the_unit_tier() {
    let unit = tier_members("unit");
    let needy = suites_that_need_the_guest_or_a_fixture(&manifest_dir().join("tests"));
    assert!(
        needy.len() > 20,
        "the scan found {} suites that reach a fixture, a tool or the kernel; \
         it is reading the wrong thing",
        needy.len()
    );
    let misfiled: Vec<&String> = needy.iter().filter(|s| unit.contains(*s)).collect();
    assert!(
        misfiled.is_empty(),
        "these reach a fixture, an oracle tool or the kernel and are in the UNIT \
         tier, which CI runs on a runner with no fixtures and no VM. They would \
         fail there, or — worse, if they learned to skip — pass having checked \
         nothing. scripts/test-targets.sh classifies by what a test calls; a suite \
         here means its call is one the patterns do not recognise: {misfiled:?}"
    );
}

/// Every suite `scripts/test-targets.sh` names in STRESS_SUITES really
/// does read the fsstress/fsx corpus.
///
/// That list is the one place in the classifier that is a list rather
/// than a rule, because the corpus is the one fixture set `chore
/// fixtures` does not build and "needs it" cannot be told from "reads it
/// when it is there" by grepping for a name: tests/stress_oracle.rs
/// cannot run without it, tests/buf_item_oracle.rs walks whatever images
/// exist and names the same files among them. A list can grow a suite
/// that has nothing to do with the corpus, and that suite would then sit
/// in a tier `chore test` never runs — coverage lost with nothing saying
/// so. This is what stops that.
#[test]
fn the_stress_tier_only_holds_suites_that_read_the_corpus() {
    let members = tier_members("stress");
    assert!(
        !members.is_empty(),
        "scripts/test-targets.sh puts nothing in the stress tier, so \
         .github/workflows/stress.yml runs nothing against the corpus it \
         spends tens of minutes building"
    );
    for suite in &members {
        let path = manifest_dir().join("tests").join(format!("{suite}.rs"));
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        assert!(
            source.contains("xfsstress-"),
            "{suite} is in STRESS_SUITES but names no xfsstress- image, so `chore \
             test` does not run it and the weekly stress workflow has no reason to"
        );
    }
}

#[test]
fn every_tier_runs_through_the_skip_and_floor_gate() {
    let chores = std::fs::read_to_string(manifest_dir().join("chores.yml")).expect("read chores");
    // One command per tier: the line that runs it. A tier that stopped
    // going through scripts/ci-test.sh would take its whole set of
    // suites out of the skip gate at once.
    let mut ungated = Vec::new();
    for tier in ["images", "stress", "oracle", "kernel", "kernel-new"] {
        let marker = format!("$(scripts/test-targets.sh {tier})");
        let line = chores
            .lines()
            .find(|line| line.contains(&marker))
            .unwrap_or_else(|| panic!("chores.yml does not run the {tier} tier at all"));
        if !line.contains("scripts/ci-test.sh") {
            ungated.push(format!("{tier}: {}", line.trim()));
        }
    }
    // Two tiers cannot use ci-test.sh's run mode, and each hands the log
    // tier.sh wrote to `ci-test.sh --gate`, which applies the same pattern
    // and the same floor: the unit tier, because that mode pins an
    // optimised profile and the unit tier is the debug one, and the cli tier,
    // because what it runs is the installed tools rather than cargo. Each is
    // gated exactly once, on its own log.
    for (tier, log) in [("unit", "tmp/logs/unit.log"), ("cli", "tmp/logs/cli.log")] {
        let gated: Vec<&str> = chores
            .lines()
            .filter(|line| line.contains("scripts/ci-test.sh --gate") && line.contains(log))
            .collect();
        assert_eq!(
            gated.len(),
            1,
            "chores.yml must gate the {tier} tier with `ci-test.sh --gate` on {log}, \
             which applies the skip pattern and the executed-test floor to the log \
             tier.sh already wrote. Found: {gated:?}"
        );
    }
    assert!(
        ungated.is_empty(),
        "these tiers do not go through scripts/ci-test.sh, so a suite in them can \
         print a skip, or execute nothing at all, and the run still reports \
         green:\n{}",
        ungated.join("\n")
    );
}
