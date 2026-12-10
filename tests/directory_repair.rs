//! A directory's redundant metadata is rebuilt from its entries by the
//! planner's directory rule, and nothing else changes (#394).
//!
//! The volume is this crate's `mkfs` on disk: a write through the driver
//! leaves a log that needs replay, which a repair refuses, so the damage
//! is made directly in the root directory's short-form header. What the
//! kernel and `xfs_repair -n` make of every kind of directory repair is
//! `tests/cli_directory_repair_kernel.rs`.

mod common;

use crate::common::volume::FileVolume;
use fs_core::{BlockDevice, BlockRead, FileDevice};
use fs_xfs::repair::{apply, plan, Exclusive, Status};
use fs_xfs::Filesystem;
use std::sync::Arc;

const BYTES: u64 = 400 * 1024 * 1024;
const SECTOR: usize = 512;

/// A volume this crate's mkfs made, on disk.
struct Volume {
    // Declared before the file, so the device is closed before the file is
    // removed: Windows does not remove a file that is still open.
    dev: Arc<FileDevice>,
    file: FileVolume,
}

impl std::ops::Deref for Volume {
    type Target = Arc<FileDevice>;
    fn deref(&self) -> &Arc<FileDevice> {
        &self.dev
    }
}

fn volume() -> Volume {
    let file = FileVolume::new("directory-repair", BYTES);
    let dev = file.device();
    fs_xfs::mkfs::format(dev.as_ref(), &fs_xfs::mkfs::Options::default()).expect("mkfs");
    dev.flush().expect("flush");
    Volume { file, dev }
}

fn mount(dev: &Volume) -> Filesystem {
    Filesystem::mount(dev.dev.clone() as Arc<dyn BlockRead>).expect("mount")
}

/// The volume as it is now: a sparse copy on disk.
fn image(dev: &Volume) -> FileVolume {
    dev.flush().unwrap();
    dev.file.snapshot()
}

/// Whether the volume holds exactly what `before` does, compared a
/// sector at a time.
fn unchanged(dev: &Volume, before: &FileVolume) -> bool {
    dev.flush().unwrap();
    dev.file.differences(before, SECTOR).is_empty()
}

#[test]
fn a_root_whose_parent_is_wrong_is_given_itself_again() {
    let dev = volume();
    let clean = image(&dev);
    let fs = mount(&dev);
    let root = fs.superblock().rootino;
    let at = fs.inode_offset(root).unwrap();
    let (inode, mut raw) = fs.read_inode_raw(root).unwrap();
    let (start, _) = inode.data_fork_range(usize::from(fs.superblock().inodesize));
    // The short-form header's parent, four bytes after the counts.
    raw[start + 2..start + 6].copy_from_slice(&0u32.to_be_bytes());
    fs_xfs::group_write::restamp_crc(&mut raw, fs_xfs::inode::offsets::CRC);
    dev.write_at(at, &raw).unwrap();
    assert!(!unchanged(&dev, &clean));

    let fs = mount(&dev);
    let access = Exclusive::asserted_by_caller();
    let planned = plan(&fs, &access);
    assert_eq!(planned.status, Status::Ready, "{:?}", planned.refusals);
    assert!(!planned.changes.is_empty(), "nothing was proposed");
    apply(&planned, dev.as_ref(), 0, &access).expect("apply");
    assert!(
        unchanged(&dev, &clean),
        "not the bytes from before the damage"
    );
    let again = plan(&mount(&dev), &access);
    assert!(again.changes.is_empty());
}

#[test]
fn a_clean_volume_is_left_alone() {
    let dev = volume();
    let fs = mount(&dev);
    let access = Exclusive::asserted_by_caller();
    let planned = plan(&fs, &access);
    assert_eq!(planned.status, Status::Ready);
    assert!(planned.changes.is_empty(), "{:?}", planned.changes);
}
