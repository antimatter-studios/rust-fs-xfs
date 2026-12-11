//! An `xfs_repair` report that says it ignored the log is not a verdict
//! (#124).
//!
//! Every write-path oracle ends the same way: the kernel replays what
//! this driver logged, and `xfs_repair -n` is asked whether the result is
//! sound. `-n` does not replay, and on an image whose log still holds
//! records the tool says so itself:
//!
//! ```text
//! ALERT: The filesystem has valuable metadata changes in a log which is being
//! ignored because the -n option was used.  Expect spurious inconsistencies
//! which may be resolved by first mounting the filesystem to replay the log.
//! ```
//!
//! A report carrying that line is not evidence either way. Read as a
//! failure it is a driver blamed for a tool's refusal to look — which is
//! what #124 was filed about, `sb_fdblocks 84960, counted 84959`. Read
//! as a pass, which is what a zero return code beside that ALERT
//! produces, it is a suite reporting green while checking nothing.
//!
//! So no oracle reads the return code by itself. They all go through
//! `common::assert_repair_agreed`, which refuses a blind report in
//! either direction and says which of the two it is.

use crate::common;

use common::{kernel_run, repair, scratch, share};

/// The oracles this rule is about: every test that asks `xfs_repair` for
/// a verdict has to read the answer through the shared check.
#[test]
fn every_oracle_reads_its_repair_report_through_the_check() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut unchecked = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("the tests directory") {
        let path = entry.expect("a directory entry").path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if name == "repair_verdict.rs" {
            continue;
        }
        let body = std::fs::read_to_string(&path).expect("a test file");
        // Only the tests that actually run the tool. A line of prose
        // naming it — every oracle's module header does — is not a run,
        // so comments do not count.
        let runs_it = body.lines().any(|l| {
            let l = l.trim_start();
            !l.starts_with("//") && (l.contains("xfs_repair -n ") || l.contains("repair::script("))
        });
        if !runs_it {
            continue;
        }
        if !body.contains("repair::assert_agreed")
            && !body.contains(common::repair::IGNORED_THE_LOG)
        {
            unchecked.push(name);
        }
    }
    assert!(
        unchecked.is_empty(),
        "these oracles read an xfs_repair report without the check that refuses a blind \
         one, so a report saying it ignored the log counts as a pass: {unchecked:?}"
    );
}

#[test]
fn direct_repair_keeps_a_verdict_outside_the_excerpt() {
    let mock = r#"
        printf 'first\n'
        head -c 70000 /dev/zero | tr '\000' x
        printf '\nvaluable metadata changes in a log\nWOULD change something\n'
        head -c 70000 /dev/zero | tr '\000' y
        printf '\nlast\n'
        false
    "#;
    let capture = repair::capture(mock.trim(), &["would", "not present"], true);
    let output = std::process::Command::new("bash")
        .args([
            "-euo",
            "pipefail",
            "-c",
            &format!("{capture}\nexit \"$repair_rc\""),
        ])
        .output()
        .expect("run the direct repair transcript wrapper");
    let report = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(report.len() < 65_700);
    assert!(report.starts_with("first\n") && report.ends_with("last\n"));
    assert!(repair::was_blind(&report));
    assert!(report.contains("xfs_repair reported: would"));
    assert!(!report.contains("not present"));
}

/// And the check has to recognise the real thing, said by the real tool.
///
/// A volume crashed with its log full is what every oracle's image looks
/// like before the kernel replays it, so this is the same report they
/// would get if the replay had not happened — the failure mode the check
/// exists to name.
#[test]
fn a_report_from_an_unreplayed_log_is_refused() {
    // THE SHARED DIRECTORY IS ALWAYS THERE. `chore fixtures` makes it
    // before anything else runs, and this test writes its scratch volume
    // beside the fixtures. An absent share is that build not having
    // happened, which has to be seen rather than skipped.
    assert!(
        share().is_dir(),
        "{} is not there: the fixtures are gitignored and generated, and this test \
         writes its scratch volume beside them. `chore fixtures` builds the set and \
         makes the directory. Tests never skip on a missing fixture.",
        share().display()
    );
    let volume = scratch::Volume::empty(
        "repair_verdict",
        &format!("{}.img", std::process::id()),
        300 * 1024 * 1024,
    );
    let name = volume.guest();

    let out = kernel_run(&format!(
        r#"
        mkfs.xfs -q -f {name} 2>&1 && echo MKFS_OK
        m=$(mktemp -d)
        mount -o loop {name} "$m" && echo MOUNT_OK
        for i in $(seq 0 199); do : > "$m/f_$i"; done
        xfs_io -x -c 'shutdown -f' "$m" && echo SHUTDOWN_OK
        umount "$m" || umount -l "$m" || echo UMOUNT_FAILED
        rmdir "$m"
        {repair}
        echo DONE
        "#,
        repair = repair::script(&name),
    ));
    assert!(
        out.contains("MKFS_OK") && out.contains("MOUNT_OK") && out.contains("SHUTDOWN_OK"),
        "building the crashed volume failed:\n{out}"
    );

    let refused = std::panic::catch_unwind(|| repair::assert_agreed(&out, "a crashed volume"));
    assert!(
        refused.is_err(),
        "xfs_repair was asked about an unreplayed log and the check accepted its \
         answer:\n{out}"
    );
}
