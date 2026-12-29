//! `write --atomic` replaces a file through one logged rename, or refuses
//! and changes nothing (#668). The crash cuts, at every write the command
//! makes, are the unit tests beside `replace_atomically`; what the kernel
//! replays and `xfs_repair -n` grades is `tests/cli_write_kernel.rs`.

use crate::cli_support;
use crate::common;

use cli_support::{fs_write, json_field, ok, pattern, scratch_dir, stderr, stdout, tool};
use common::image::Snapshot;
use fs_core::FileDevice;
use fs_xfs::Filesystem;
use std::io::Write;
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::Arc;

fn volume(dir: &Path) -> String {
    let path = dir.join("atomic.img");
    ok(tool("mkfs.xfs").args(["--size", "320M"]).arg(&path));
    path.to_str().unwrap().to_string()
}

/// `fs.xfs IMAGE write ARGS...` with `bytes` on stdin.
fn write(image: &str, args: &[&str], bytes: &[u8]) -> Output {
    let mut child = tool("fs.xfs")
        .arg(image)
        .arg("write")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fs.xfs write");
    let mut stdin = child.stdin.take().unwrap();
    if let Err(e) = stdin.write_all(bytes) {
        // A command that refuses its arguments exits before reading stdin;
        // the closed pipe reports that refusal, not a failure of the test.
        // The caller still asserts the status and the refusal message.
        assert_eq!(
            e.kind(),
            std::io::ErrorKind::BrokenPipe,
            "writing stdin of fs.xfs write: {e}"
        );
    }
    drop(stdin);
    child.wait_with_output().unwrap()
}

/// The inode `path` names, and its contents.
fn read(image: &str, path: &str) -> (u64, Vec<u8>) {
    let fs = Filesystem::mount(Arc::new(FileDevice::open(image).unwrap())).unwrap();
    let file = fs.open(path).unwrap();
    (file.inode().ino, file.read_all().unwrap())
}

#[track_caller]
fn refused(out: &Output, code: i32, reason: &str) {
    assert_eq!(out.status.code(), Some(code), "{}", stderr(out));
    assert!(
        stderr(out).contains(reason),
        "the refusal does not say {reason:?}: {}",
        stderr(out)
    );
}

#[test]
fn write_atomic_replaces_a_file_of_any_length_through_a_new_inode() {
    let scratch = scratch_dir("write-atomic");
    let image = volume(scratch.path());
    let old = pattern(70_000, 1);
    assert!(fs_write(&image, "/f", &old).status.success());
    let (mut before, _) = read(&image, "/f");

    for new in [pattern(123_457, 2), pattern(10, 3), Vec::new()] {
        let out = write(&image, &["--atomic", "/f"], &new);
        assert!(out.status.success(), "{}", stderr(&out));
        let report = stdout(&out);
        assert_eq!(json_field(&report, "result"), "replaced", "{report}");
        assert_eq!(json_field(&report, "atomic"), "true", "{report}");
        let (after, bytes) = read(&image, "/f");
        assert!(bytes == new, "/f does not hold the {} new bytes", new.len());
        assert_ne!(after, before, "the file was changed in place, not replaced");
        before = after;
        let dirty = stdout(&ok(tool("fs.xfs").args([&image, "get", "dirty", "--text"])));
        assert_eq!(dirty.trim(), "false", "write --atomic left the log dirty");
    }
    let out = write(&image, &["--atomic", "/new"], b"fresh");
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(json_field(&stdout(&out), "result"), "created");
    assert_eq!(read(&image, "/new").1, b"fresh");
}

#[test]
fn write_without_atomic_still_overwrites_the_same_inode_in_place() {
    let scratch = scratch_dir("write-in-place");
    let image = volume(scratch.path());
    assert!(fs_write(&image, "/f", &pattern(9000, 1)).status.success());
    let (before, _) = read(&image, "/f");
    let new = pattern(9000, 2);
    let out = write(&image, &["/f"], &new);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(json_field(&stdout(&out), "result"), "overwritten");
    assert_eq!(read(&image, "/f"), (before, new));
}

#[test]
fn write_atomic_on_a_file_with_two_names_refuses_and_changes_nothing() {
    let scratch = scratch_dir("write-atomic-links");
    let image = volume(scratch.path());
    assert!(fs_write(&image, "/a", &pattern(5000, 1)).status.success());
    ok(tool("fs.xfs").args([&image, "ln", "/a", "/b"]));
    let before = Snapshot::of(&image);
    let out = write(&image, &["--atomic", "/a"], &pattern(6000, 2));
    refused(
        &out,
        3,
        "--atomic: /a has 2 names; replacing one would leave the others on the old \
         contents; nothing was written",
    );
    before.assert_unchanged(&image, "a refused write --atomic");
}

#[test]
fn write_atomic_with_at_is_refused_before_the_image_is_touched() {
    let scratch = scratch_dir("write-atomic-at");
    let image = volume(scratch.path());
    assert!(fs_write(&image, "/f", &pattern(5000, 1)).status.success());
    let before = Snapshot::of(&image);
    let out = write(&image, &["--atomic", "--at", "0", "/f"], b"xy");
    refused(
        &out,
        2,
        "--atomic does not apply to --at, which writes in place",
    );
    before.assert_unchanged(&image, "write --atomic --at");
}

#[test]
fn write_help_lists_atomic_and_says_at_can_be_left_half_written() {
    let help = stdout(&ok(tool("fs.xfs").args(["x.img", "write", "--help"])));
    assert!(help.contains("--atomic"), "{help}");
    assert!(
        help.contains("A crash or power loss part-way through can leave that range half written"),
        "{help}"
    );
}
