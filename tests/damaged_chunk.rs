//! A file is not created where Linux would refuse to read it.
//!
//! Linux reads a whole cluster of inodes at a time and refuses all of it over one inode
//! whose `di_next_unlinked` is zero, as older releases of this driver left it. The new
//! inode's cluster is looked at, and that of the directory the create changes.

use crate::common::{damaged, image};

use damaged::{mount, Image, CLUSTER};
use fs_core::FileDevice;
use fs_xfs::{Error, Filesystem};
use image::Snapshot;
#[cfg(feature = "ffi")]
use std::ffi::{CStr, CString};

fn refused(fs: &Filesystem, damaged: u64) {
    let root = fs.superblock().rootino;
    let why = fs
        .create_file(root, b"new", 0o100644)
        .expect_err("a file was created where Linux cannot read it");
    assert!(matches!(why, Error::Io(_)), "{why:?}");
    let why = why.to_string();
    for part in [
        &format!("inode {damaged} ") as &str,
        "di_next_unlinked",
        "xfs_repair",
    ] {
        assert!(why.contains(part), "no {part:?} in: {why}");
    }
    assert!(!why.contains("unsupported"), "{why}");
    assert!(fs.lookup_path("/new").is_err(), "a name was left");
    assert!(fs.create_directory(root, b"new", 0o040755).is_err());
    assert!(fs.create_symlink(root, b"new", b"f0").is_err());
    assert_eq!(fs.read_path("/f99").expect("read"), b"");
}

#[test]
fn a_damaged_neighbour_of_the_new_inode_refuses_the_create() {
    let image = Image::new("neighbour");
    let next = image.next();
    let neighbour = next / CLUSTER * CLUSTER + (next + 1) % CLUSTER;
    let root = mount(image.device()).superblock().rootino;
    assert_ne!(next / CLUSTER, root / CLUSTER);
    image.damage(neighbour);
    refused(&mount(image.device()), neighbour);
}

#[test]
fn a_damaged_neighbour_of_the_directory_refuses_the_create() {
    let image = Image::new("directory");
    let root = mount(image.device()).superblock().rootino;
    assert_ne!(image.next() / CLUSTER, root / CLUSTER);
    image.damage(root / CLUSTER * CLUSTER + 9);
    refused(&mount(image.device()), root / CLUSTER * CLUSTER + 9);
}

/// Linux still reads the new file and its directory.
#[test]
fn damage_in_another_cluster_does_not_refuse_the_create() {
    let image = Image::new("elsewhere");
    let next = image.next();
    let root = mount(image.device()).superblock().rootino;
    let other = [root + CLUSTER, next + CLUSTER, next - CLUSTER]
        .into_iter()
        .find(|i| i / CLUSTER != next / CLUSTER && i / CLUSTER != root / CLUSTER)
        .expect("a third cluster");
    image.damage(other);
    let fs = mount(image.device());
    fs.create_file(root, b"new", 0o100644).expect("create");
    fs.unmount().expect("unmount");
}

#[test]
fn a_sound_volume_takes_files_across_new_chunks() {
    let image = Image::new("sound");
    let fs = mount(image.device());
    let root = fs.superblock().rootino;
    for i in 0..200 {
        fs.create_file(root, format!("new{i}").as_bytes(), 0o100644)
            .expect("create");
        if i % 50 == 0 {
            fs.sync().expect("sync");
        }
    }
    fs.unmount().expect("unmount");
}

/// Through the C interface: an I/O error, with the whole message.
#[test]
#[cfg(feature = "ffi")]
fn the_c_interface_says_what_is_wrong() {
    use fs_xfs::capi::*;
    let image = Image::new("capi");
    let root = mount(image.device()).superblock().rootino;
    let damaged = root / CLUSTER * CLUSTER + 9;
    image.damage(damaged);
    let device = CString::new(image.0.to_str().unwrap()).unwrap();
    let name = CString::new("/new").unwrap();
    unsafe {
        let fs = fs_xfs_mount_rw(device.as_ptr());
        assert!(!fs.is_null());
        assert_eq!(fs_xfs_create(fs, name.as_ptr(), 0o644), 0);
        assert_eq!(fs_xfs_last_errno(), 5, "EIO");
        let why = CStr::from_ptr(fs_xfs_last_error())
            .to_str()
            .unwrap()
            .to_string();
        fs_xfs_umount(fs);
        for part in [
            &format!("inode {damaged} ") as &str,
            "di_next_unlinked",
            "xfs_repair",
        ] {
            assert!(why.contains(part), "no {part:?} in: {why}");
        }
        assert!(!why.contains("unsupported"), "{why}");
    }
}

/// A name put in a directory Linux cannot read is lost to it as a new file is.
#[test]
fn links_and_renames_into_a_damaged_directory_are_refused() {
    let image = Image::new("names");
    let fs = mount(image.device());
    let root = fs.superblock().rootino;
    // A directory in another cluster than the root's, and a file in it.
    let (other, _) = fs
        .create_directory(root, b"other", 0o040755)
        .expect("mkdir");
    let (file, _) = fs.create_file(other, b"file", 0o100644).expect("create");
    fs.unmount().expect("unmount");
    assert_ne!(other / CLUSTER, root / CLUSTER);
    image.damage(root / CLUSTER * CLUSTER + 9);
    let fs = mount(image.device());
    for refused in [
        fs.link(file, root, b"linked"),
        fs.rename(other, b"file", root, b"moved"),
        fs.rename(other, b"file", root, b"f0"),
        fs.rename(root, b"f1", root, b"renamed"),
        fs.rename_in_directory(root, b"f1", b"x"),
    ] {
        let why = refused.expect_err("a name was put where Linux cannot read it");
        assert!(why.to_string().contains("di_next_unlinked"), "{why}");
    }
    fs.rename(other, b"file", other, b"elsewhere")
        .expect("a directory Linux can read");
}

/// A refused change writes nothing: the volume is as it was when it is dropped, and
/// when it is unmounted.
#[test]
fn a_refusal_changes_nothing_on_the_volume() {
    type Refusal<'a> = (&'a str, Box<dyn Fn(&Filesystem) -> fs_xfs::Result<()>>);

    // Damage in the folder's cluster: every change that puts a name in it.
    let folder = Image::new("unchanged-folder");
    let fs = mount(folder.device());
    let root = fs.superblock().rootino;
    let (other, _) = fs
        .create_directory(root, b"other", 0o040755)
        .expect("mkdir");
    let (file, _) = fs.create_file(other, b"file", 0o100644).expect("create");
    fs.unmount().expect("unmount");
    assert_ne!(other / CLUSTER, root / CLUSTER);
    folder.damage(root / CLUSTER * CLUSTER + 9);
    let in_folder: Vec<Refusal> = vec![
        (
            "create a file",
            Box::new(move |fs| fs.create_file(root, b"new", 0o100644).map(drop)),
        ),
        (
            "create a folder",
            Box::new(move |fs| fs.create_directory(root, b"new", 0o040755).map(drop)),
        ),
        (
            "create a symbolic link",
            Box::new(move |fs| fs.create_symlink(root, b"new", b"f0").map(drop)),
        ),
        (
            "link",
            Box::new(move |fs| fs.link(file, root, b"linked").map(drop)),
        ),
        (
            "rename into",
            Box::new(move |fs| fs.rename(other, b"file", root, b"moved").map(drop)),
        ),
        (
            "rename over a name in",
            Box::new(move |fs| fs.rename(other, b"file", root, b"f0").map(drop)),
        ),
        (
            "rename within",
            Box::new(move |fs| fs.rename(root, b"f1", root, b"renamed").map(drop)),
        ),
        (
            "rename within the directory",
            Box::new(move |fs| fs.rename_in_directory(root, b"f1", b"x").map(drop)),
        ),
    ];

    // Damage beside the inode a create would take, not in the folder's cluster.
    let new_inode = Image::new("unchanged-new-inode");
    let next = new_inode.next();
    assert_ne!(next / CLUSTER, root / CLUSTER);
    new_inode.damage(next / CLUSTER * CLUSTER + (next + 1) % CLUSTER);
    let beside_new: Vec<Refusal> = vec![(
        "create beside the new inode",
        Box::new(move |fs| fs.create_file(root, b"new", 0o100644).map(drop)),
    )];

    for (image, refusals) in [(&folder, in_folder), (&new_inode, beside_new)] {
        for (what, refusal) in &refusals {
            // Dropped, the volume is as it was. Unmounted, it is as a copy left alone
            // and unmounted is: unmounting writes its own record to the log.
            let before = Snapshot::of(&image.0);
            let fs = mount(image.device());
            let why = refusal(&fs).expect_err(what);
            assert!(
                why.to_string().contains("nothing was changed"),
                "{what}: {why}"
            );
            drop(fs);
            before.assert_unchanged(&image.0, &format!("{what}, then drop"));

            let control = Snapshot::of(&image.0);
            mount(FileDevice::open_rw(control.path().to_str().unwrap()).expect("open"))
                .unmount()
                .expect("unmount the copy");
            let fs = mount(image.device());
            refusal(&fs).expect_err(what);
            fs.unmount().expect("unmount");
            control.assert_unchanged(&image.0, &format!("{what}, then unmount"));
        }
    }
}
