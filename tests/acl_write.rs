//! POSIX ACLs are set, kept in step with the mode, removed and inherited
//! (#390).
//!
//! These cases need no tool and no fixture: the volume is made by this
//! crate's own `mkfs` on a sparse volume file. What the kernel's own ACL
//! code makes of the same requests is `tests/acl_write_oracle.rs`, and
//! inheritance on create against the kernel's is
//! `tests/create_default_acl_oracle.rs`.

use crate::common::volume::FileVolume;
use fs_core::BlockDevice;
use fs_xfs::acl::{AclEntry, AclKind};
use fs_xfs::format::acl::tag;
use fs_xfs::write::AttrChange;
use fs_xfs::{Error, Filesystem};
use std::sync::Arc;

const BYTES: u64 = 300 * 1024 * 1024;

/// A mounted volume, on disk, and the file that holds it.
fn mounted() -> (FileVolume, Filesystem) {
    let volume = FileVolume::new("acl-write", BYTES);
    let dev = volume.device();
    fs_xfs::mkfs::format(dev.as_ref(), &fs_xfs::mkfs::Options::default()).expect("mkfs");
    let fs = Filesystem::mount_rw(dev as Arc<dyn BlockDevice>).expect("mount_rw");
    (volume, fs)
}

fn e(tag: u32, id: u32, perm: u16) -> AclEntry {
    AclEntry { tag, id, perm }
}

fn perm(fs: &Filesystem, ino: u64) -> u16 {
    fs.read_inode(ino).expect("inode").mode & 0o7777
}

fn named() -> Vec<AclEntry> {
    vec![
        e(tag::USER_OBJ, 0, 6),
        e(tag::USER, 1000, 4),
        e(tag::GROUP_OBJ, 0, 4),
        e(tag::MASK, 0, 6),
        e(tag::OTHER, 0, 0),
    ]
}

#[test]
fn an_access_acl_sets_the_mode_it_implies_and_reads_back() {
    let (_volume, fs) = mounted();
    let root = fs.superblock().rootino;
    let (f, _) = fs.create_file(root, b"f", 0o100644).expect("create");
    fs.set_acl(f, AclKind::Access, &named()).expect("set");
    assert_eq!(fs.acl(f, AclKind::Access).expect("read"), Some(named()));
    assert_eq!(perm(&fs, f), 0o660, "the mask is the group bits");
}

#[test]
fn an_acl_the_mode_already_says_is_stored_as_the_mode() {
    let (_volume, fs) = mounted();
    let root = fs.superblock().rootino;
    let (f, _) = fs.create_file(root, b"f", 0o100644).expect("create");
    fs.set_acl(
        f,
        AclKind::Access,
        &[
            e(tag::USER_OBJ, 0, 7),
            e(tag::GROUP_OBJ, 0, 5),
            e(tag::OTHER, 0, 1),
        ],
    )
    .expect("set");
    assert_eq!(fs.acl(f, AclKind::Access).expect("read"), None);
    assert_eq!(perm(&fs, f), 0o751);
}

#[test]
fn chmod_moves_an_acls_base_entries_and_set_attributes_will_not() {
    let (_volume, fs) = mounted();
    let root = fs.superblock().rootino;
    let (f, _) = fs.create_file(root, b"f", 0o100644).expect("create");
    fs.set_acl(f, AclKind::Access, &named()).expect("set");
    fs.chmod(f, 0o750).expect("chmod");
    assert_eq!(perm(&fs, f), 0o750);
    let acl = fs.acl(f, AclKind::Access).expect("read").expect("an acl");
    let p = |t: u32| acl.iter().find(|x| x.tag == t).expect("entry").perm;
    assert_eq!((p(tag::USER_OBJ), p(tag::MASK), p(tag::OTHER)), (7, 5, 0));
    assert_eq!(
        p(tag::GROUP_OBJ),
        4,
        "the owning group is left alone under a mask"
    );
    let inode = fs.read_inode(f).expect("inode");
    let refused = fs.set_attributes(
        &inode,
        &AttrChange {
            permissions: Some(0o700),
            ..AttrChange::default()
        },
    );
    assert!(
        matches!(refused, Err(Error::UnsupportedFeature(_))),
        "{refused:?}"
    );
}

#[test]
fn removing_an_acl_keeps_the_mode_and_a_default_needs_a_directory() {
    let (_volume, fs) = mounted();
    let root = fs.superblock().rootino;
    let (f, _) = fs.create_file(root, b"f", 0o100644).expect("create");
    fs.set_acl(f, AclKind::Access, &named()).expect("set");
    fs.remove_acl(f, AclKind::Access).expect("remove");
    assert_eq!(fs.acl(f, AclKind::Access).expect("read"), None);
    assert_eq!(perm(&fs, f), 0o660);
    assert!(matches!(
        fs.set_acl(f, AclKind::Default, &named()),
        Err(Error::NotADirectory)
    ));
}

#[test]
fn a_new_inode_inherits_its_directorys_default() {
    let (_volume, fs) = mounted();
    let root = fs.superblock().rootino;
    let (d, _) = fs.create_directory(root, b"d", 0o040755).expect("mkdir");
    let default = vec![
        e(tag::USER_OBJ, 0, 7),
        e(tag::USER, 1000, 7),
        e(tag::GROUP_OBJ, 0, 5),
        e(tag::MASK, 0, 7),
        e(tag::OTHER, 0, 5),
    ];
    fs.set_acl(d, AclKind::Default, &default).expect("default");
    let (f, _) = fs
        .create_file(d, b"f", 0o100640)
        .expect("create under a default");
    assert_eq!(
        perm(&fs, f),
        0o640,
        "the mode asked for narrows the default"
    );
    let access = fs
        .acl(f, AclKind::Access)
        .expect("read")
        .expect("inherited");
    assert!(access.iter().any(|x| x.tag == tag::USER && x.id == 1000));
    let (sub, _) = fs
        .create_directory(d, b"sub", 0o040755)
        .expect("mkdir under a default");
    assert_eq!(fs.acl(sub, AclKind::Default).expect("read"), Some(default));
}

/// Take every free block of the volume for file `ino`, so that nothing more
/// can be allocated. In pieces large enough that the file's extents still
/// fit in its inode.
fn fill(fs: &Filesystem, ino: u64) {
    let bs = u64::from(fs.superblock().blocksize);
    let mut at = 0u64;
    loop {
        let piece = (free_blocks(fs) * bs).min(64 << 20);
        if piece == 0 {
            return;
        }
        fs.write(ino, at, &vec![0u8; piece as usize])
            .unwrap_or_else(|e| panic!("filling the volume at {at}: {e}"));
        at += piece;
    }
}

fn free_blocks(fs: &Filesystem) -> u64 {
    (0..fs.superblock().agcount)
        .map(|ag| u64::from(fs.agf(ag).expect("agf").freeblks))
        .sum()
}

fn free_inodes(fs: &Filesystem) -> Vec<(u32, u32)> {
    (0..fs.superblock().agcount)
        .map(|ag| fs.read_agi(ag).expect("agi"))
        .map(|agi| (agi.count, agi.freecount))
        .collect()
}

/// A create whose inherited ACL needs a block no group has is refused whole
/// (#764): no name, no inode, not a byte of the volume changed, and a retry
/// is refused for the same reason rather than told the name exists.
#[test]
fn a_create_whose_inherited_acl_has_no_block_leaves_no_name() {
    let (volume, fs) = mounted();
    let root = fs.superblock().rootino;
    let (d, _) = fs.create_directory(root, b"d", 0o040755).expect("mkdir");
    // Forty named users: too long for the inode, so it needs a leaf block.
    let mut default = named();
    default.extend((2000..2040).map(|id| e(tag::USER, id, 4)));
    fs.set_acl(d, AclKind::Default, &default).expect("default");
    let (big, _) = fs.create_file(root, b"big", 0o100644).expect("create");
    fill(&fs, big);

    fs.sync().expect("sync");
    let before = volume.snapshot();
    let inodes = free_inodes(&fs);
    let parent = fs.read_inode_raw(d).expect("the directory").1;
    for _ in 0..2 {
        for (what, made) in [
            ("create_file", fs.create_file(d, b"f", 0o100644)),
            ("create_directory", fs.create_directory(d, b"s", 0o040755)),
        ] {
            assert!(matches!(made, Err(Error::NoSpace(_))), "{what}: {made:?}");
            let names = fs.list_path("/d").expect("list");
            assert!(
                names.iter().all(|n| n.name == b"." || n.name == b".."),
                "{what} was refused and left a name: {names:?}"
            );
        }
    }
    assert_eq!(free_inodes(&fs), inodes, "a refused create kept an inode");
    assert_eq!(
        fs.read_inode_raw(d).expect("the directory").1,
        parent,
        "a refused create changed the directory"
    );
    fs.sync().expect("sync");
    assert!(
        volume.same_as(&before),
        "a refused create wrote to the volume"
    );
}
