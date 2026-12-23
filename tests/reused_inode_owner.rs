//! A create that takes a slot a removed file used is owned by nobody but
//! root (#762).
//!
//! `include/fs_xfs.h` promises that a new inode is owned by uid 0 and gid
//! 0. A create reads the free slot and changes what a new file needs
//! changed, and the owner was not among it, so a new file belonged to
//! whoever owned the file removed before it. The kernel's verdict on the
//! quota charge is in `quota_accounting_oracle.rs`.

use crate::common::volume::FileVolume;
use fs_core::BlockDevice;
use fs_xfs::format::log_items::log_dinode::offsets;
use fs_xfs::Filesystem;

const BYTES: u64 = 320 * 1024 * 1024;
const CRC: usize = 100;

/// `(di_uid, di_gid, project id)` of inode `ino`, from its raw bytes.
fn owner(fs: &Filesystem, ino: u64) -> (u32, u32, u32) {
    let (_, raw) = fs.read_inode_raw(ino).expect("read the inode");
    let be32 = |at: usize| u32::from_be_bytes(raw[at..at + 4].try_into().unwrap());
    let be16 = |at: usize| u32::from(u16::from_be_bytes(raw[at..at + 2].try_into().unwrap()));
    (
        be32(offsets::UID),
        be32(offsets::GID),
        be16(offsets::PROJID_HI) << 16 | be16(offsets::PROJID_LO),
    )
}

/// A volume whose next create takes the slot of a removed file that uid
/// 1000, gid 1001 and project 65553 owned, and that slot's inode number.
fn volume_with_a_used_slot() -> (FileVolume, Filesystem, u64) {
    let volume = FileVolume::new("reused-inode-owner", BYTES);
    let device = volume.device();
    fs_xfs::mkfs::format(device.as_ref(), &fs_xfs::mkfs::Options::default()).expect("mkfs");

    let fs = Filesystem::mount_rw(device.clone()).expect("mount the new volume");
    let root = fs.superblock().rootino;
    let ino = fs.create_file(root, b"removed", 0o644).expect("create").0;
    let at = fs.inode_offset(ino).expect("the inode's address");
    let size = usize::from(fs.superblock().inodesize);
    fs.unmount().expect("unmount");

    let mut raw = volume.read(at, size);
    raw[offsets::UID..offsets::UID + 4].copy_from_slice(&1000u32.to_be_bytes());
    raw[offsets::GID..offsets::GID + 4].copy_from_slice(&1001u32.to_be_bytes());
    // 65553 is 0x10011: both halves of the id are non-zero.
    raw[offsets::PROJID_LO..offsets::PROJID_LO + 2].copy_from_slice(&0x11u16.to_be_bytes());
    raw[offsets::PROJID_HI..offsets::PROJID_HI + 2].copy_from_slice(&1u16.to_be_bytes());
    raw[CRC..CRC + 4].fill(0);
    let crc = crc32c::crc32c(&raw);
    raw[CRC..CRC + 4].copy_from_slice(&crc.to_le_bytes());
    device.write_at(at, &raw).expect("give the file an owner");

    let fs = Filesystem::mount_rw(device).expect("mount the volume again");
    assert_eq!(owner(&fs, ino), (1000, 1001, 65553), "the file's owner");
    fs.unlink_file(root, b"removed").expect("remove the file");
    (volume, fs, ino)
}

/// Make something in the used slot, and return `(what, its owner)`.
fn owners_after_reuse() -> Vec<(&'static str, (u32, u32, u32))> {
    type Make = fn(&Filesystem, u64) -> u64;
    let kinds: [(&str, Make); 3] = [
        ("a file", |fs, root| {
            fs.create_file(root, b"new", 0o644).expect("create").0
        }),
        ("a directory", |fs, root| {
            fs.create_directory(root, b"new", 0o755).expect("mkdir").0
        }),
        ("a symlink", |fs, root| {
            fs.create_symlink(root, b"new", b"target").expect("link").0
        }),
    ];
    kinds
        .into_iter()
        .map(|(what, make)| {
            let (_volume, fs, used) = volume_with_a_used_slot();
            let ino = make(&fs, fs.superblock().rootino);
            assert_eq!(ino, used, "{what} takes the removed file's slot");
            (what, owner(&fs, ino))
        })
        .collect()
}

#[test]
fn a_new_inode_in_a_used_slot_belongs_to_uid_0_and_gid_0() {
    for (what, (uid, gid, _)) in owners_after_reuse() {
        assert_eq!((uid, gid), (0, 0), "{what}: uid and gid");
    }
}

/// The parent here does not pass its project on, so the new inode is in
/// project 0, not in the removed file's.
#[test]
fn a_new_inode_in_a_used_slot_is_in_no_project() {
    for (what, (_, _, project)) in owners_after_reuse() {
        assert_eq!(project, 0, "{what}: project id");
    }
}
