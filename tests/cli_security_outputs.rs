//! `read -o` and `xattr -o` stage through a private, non-followed partial
//! and never overwrite the image being read.

use crate::cli_support;
use crate::common::image::small_file;
use crate::common::volume::FileVolume;

use cli_support::{scratch_dir, stderr, tool};
use fs_core::FileDevice;
use fs_xfs::attr_write::XattrMode;
use fs_xfs::Filesystem;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::sync::Arc;

fn image(volume: &FileVolume) -> std::path::PathBuf {
    let path = volume.path().to_path_buf();
    let dev = volume.device();
    fs_xfs::mkfs::format(dev.as_ref(), &fs_xfs::mkfs::Options::default()).expect("mkfs");
    drop(dev);
    let fs = Filesystem::mount_rw(Arc::new(FileDevice::open_rw(&path).unwrap())).unwrap();
    let root = fs.superblock().rootino;
    let (ino, _) = fs.create_file(root, b"f", 0o100_644).unwrap();
    fs.write_into_empty_file(ino, b"payload").unwrap();
    fs.set_xattr(ino, b"user.test", b"attribute-value", XattrMode::Create)
        .unwrap();
    fs.unmount().unwrap();
    path
}

#[cfg(unix)]
#[test]
fn read_and_xattr_output_refuse_a_symlinked_partial_and_an_image_alias() {
    let scratch = scratch_dir("cli-security-outputs");
    let volume = FileVolume::new("cli-security-outputs", 300 << 20);
    let source = image(&volume);
    let img = source.to_str().unwrap();

    for (verb, args) in [
        ("read", vec![img, "read", "/f", "-o"]),
        ("xattr", vec![img, "xattr", "/f", "user.test", "-o"]),
    ] {
        let sentinel = scratch.path().join(format!("{verb}-sentinel"));
        std::fs::write(&sentinel, b"keep").unwrap();
        let dest = scratch.path().join(format!("{verb}-dest"));
        let partial = scratch.path().join(format!("{verb}-dest.partial"));
        symlink(&sentinel, &partial).unwrap();

        let out = tool("fs.xfs").args(&args).arg(&dest).output().unwrap();
        assert!(
            !out.status.success(),
            "{verb} -o accepted a pre-existing symlinked partial: {}",
            stderr(&out)
        );
        assert_eq!(
            small_file(&sentinel).unwrap(),
            b"keep",
            "{verb} -o followed DEST.partial and overwrote the sentinel"
        );
        assert!(
            std::fs::symlink_metadata(&partial).is_ok(),
            "{verb} -o removed another command's partial"
        );
    }

    for args in [
        vec![img, "read", "/f", "-o", img],
        vec![img, "xattr", "/f", "user.test", "-o", img],
    ] {
        let out = tool("fs.xfs").args(&args).output().unwrap();
        assert!(
            !out.status.success(),
            "-o IMAGE was accepted for {args:?}: {}",
            stderr(&out)
        );
        let mounted = Filesystem::mount(Arc::new(FileDevice::open(&source).unwrap()))
            .expect("the source image is still mountable after -o IMAGE");
        let file = mounted.open("/f").unwrap();
        assert_eq!(file.read_all().unwrap(), b"payload");
    }
}
