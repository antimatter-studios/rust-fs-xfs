//! `import --replace` onto a file with more than one name refuses and
//! changes nothing. The publish renames the new file over PATH, so the
//! file's other names would keep the old contents: the names that shared
//! one file would silently hold two.

use crate::cli_support;
#[path = "common/image.rs"]
#[allow(dead_code)]
mod image;

use cli_support::{fs_write, ok, pattern, scratch_dir, stderr, tool};
use image::Snapshot;

#[test]
fn import_replace_on_a_file_with_two_names_refuses_and_changes_nothing() {
    let scratch = scratch_dir("import-replace-links");
    let image = scratch.path().join("links.img");
    ok(tool("mkfs.xfs").args(["--size", "320M"]).arg(&image));
    let image = image.to_str().unwrap().to_string();
    assert!(fs_write(&image, "/a", &pattern(5000, 1)).status.success());
    ok(tool("fs.xfs").args([&image, "ln", "/a", "/b"]));
    let source = scratch.path().join("new.bin");
    std::fs::write(&source, pattern(6000, 2)).unwrap();

    let before = Snapshot::of(&image);
    let out = tool("fs.xfs")
        .arg(&image)
        .args(["import", "--replace"])
        .arg(&source)
        .arg("/a")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    let reason = "/a has 2 names; replacing one would leave the others on the old contents";
    assert!(
        stderr(&out).contains(reason),
        "the refusal does not say {reason:?}: {}",
        stderr(&out)
    );
    before.assert_unchanged(&image, "a refused import --replace");
}

#[test]
fn import_help_says_replace_refuses_a_file_with_more_than_one_name() {
    let help = cli_support::stdout(&ok(tool("fs.xfs").args(["x.img", "import", "--help"])));
    assert!(
        help.contains("--replace refuses (exit 3), before the image is opened for writing, a file with more than one name"),
        "{help}"
    );
}
