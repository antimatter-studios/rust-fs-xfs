use crate::cli_support;

use cli_support::{fs_write, ok, pattern, scratch_dir, stderr, tool};
use fs_core::FileDevice;
use fs_xfs::Filesystem;
use std::path::Path;
use std::sync::Arc;

fn mount_rw(path: &Path) -> Filesystem {
    Filesystem::mount_rw(Arc::new(FileDevice::open_rw(path).unwrap())).unwrap()
}

#[test]
fn cli_write_creates_the_same_metadata_as_create_then_fill() {
    let scratch = scratch_dir("write-create");
    let reference = scratch.path().join("reference.img");
    let actual = scratch.path().join("actual.img");
    for path in [&reference, &actual] {
        ok(tool("mkfs.xfs").args(["--size", "320M"]).arg(path));
        let fs = mount_rw(path);
        for n in 1..=8 {
            let name = format!("{n:031}");
            fs.create_file(fs.superblock().rootino, name.as_bytes(), 0o100644)
                .unwrap();
        }
        fs.unmount().unwrap();
    }

    let payload = pattern(256 * 1024 + 3, 651);
    // This is the sequence the CLI used before spooling stdin.
    let fs = mount_rw(&reference);
    let (ino, _) = fs
        .create_file(fs.superblock().rootino, b"x", 0o100644)
        .unwrap();
    fs.write_into_empty_file(ino, &payload).unwrap();
    fs.unmount().unwrap();

    let result = fs_write(actual.to_str().unwrap(), "/x", &payload);
    assert!(result.status.success(), "{}", stderr(&result));

    let expected_fs = Filesystem::mount(Arc::new(FileDevice::open(reference).unwrap())).unwrap();
    let actual_fs = Filesystem::mount(Arc::new(FileDevice::open(actual).unwrap())).unwrap();
    let expected_root = expected_fs.root().unwrap();
    let actual_root = actual_fs.root().unwrap();
    assert_eq!(
        actual_root.entries().unwrap(),
        expected_root.entries().unwrap()
    );
    assert_eq!(actual_root.inode().format, expected_root.inode().format);
    assert_eq!(actual_root.inode().nblocks, expected_root.inode().nblocks);

    let expected_file = expected_root.open_child(b"x").unwrap();
    let actual_file = actual_root.open_child(b"x").unwrap();
    assert_eq!(actual_file.inode().ino, expected_file.inode().ino);
    assert_eq!(actual_file.inode().nblocks, expected_file.inode().nblocks);
    assert_eq!(
        actual_fs
            .data_extents(actual_file.inode(), actual_file.raw())
            .unwrap(),
        expected_fs
            .data_extents(expected_file.inode(), expected_file.raw())
            .unwrap()
    );
}
