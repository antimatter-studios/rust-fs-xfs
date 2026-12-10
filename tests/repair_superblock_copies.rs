//! A damaged secondary superblock is rewritten from the primary, and only
//! that copy (#391).
//!
//! Each case damages a copy on a volume this crate's `mkfs` made on
//! disk, plans a repair, applies it and checks the volume again: one
//! field, or the checksum alone, is repaired; a copy naming another
//! filesystem, and two damaged copies, refuse the plan, and nothing is
//! written. What `xfs_db` and `xfs_repair -n` make of a repair is
//! `tests/cli_superblock_repair_oracle.rs`.

mod common;

use crate::common::volume::FileVolume;
use fs_core::{BlockDevice, BlockRead, FileDevice};
use fs_xfs::check::Code;
use fs_xfs::repair::{apply, plan, Exclusive, Status};
use fs_xfs::Filesystem;
use std::sync::Arc;

const BYTES: u64 = 400 * 1024 * 1024;

const SECT: usize = 512;
const LOGBLOCKS: usize = 96;
const UUID: usize = 32;
const CRC: usize = 224;

/// A volume this crate's mkfs made, on disk.
struct Volume {
    file: FileVolume,
    dev: Arc<FileDevice>,
}

impl std::ops::Deref for Volume {
    type Target = Arc<FileDevice>;
    fn deref(&self) -> &Arc<FileDevice> {
        &self.dev
    }
}

fn volume() -> Volume {
    let file = FileVolume::new("sb-copies", BYTES);
    let dev = file.device();
    let options = fs_xfs::mkfs::Options {
        agcount: Some(4),
        ..fs_xfs::mkfs::Options::default()
    };
    fs_xfs::mkfs::format(dev.as_ref(), &options).expect("mkfs");
    dev.flush().expect("flush");
    Volume { file, dev }
}

fn mount(dev: &Volume) -> Filesystem {
    Filesystem::mount(dev.dev.clone() as Arc<dyn BlockRead>).expect("mount")
}

/// Where group `ag`'s superblock copy starts.
fn copy_at(dev: &Volume, ag: u64) -> u64 {
    let sb = mount(dev).superblock().clone();
    ag * u64::from(sb.agblocks) * u64::from(sb.blocksize)
}

/// Change group `ag`'s copy with `edit`, and stamp its checksum again
/// when `restamp` says so.
fn damage(dev: &Volume, ag: u64, restamp: bool, edit: impl Fn(&mut [u8])) {
    let at = copy_at(dev, ag);
    let mut sector = vec![0u8; SECT];
    dev.read_at(at, &mut sector).unwrap();
    edit(&mut sector);
    if restamp {
        fs_xfs::group_write::restamp_crc(&mut sector, CRC);
    }
    dev.write_at(at, &sector).unwrap();
    dev.flush().unwrap();
}

/// The volume as it is now: a sparse copy on disk.
fn image(dev: &Volume) -> FileVolume {
    dev.flush().unwrap();
    dev.file.snapshot()
}

/// Whether the volume still holds exactly what `before` does.
fn unchanged(dev: &Volume, before: &FileVolume) -> bool {
    dev.flush().unwrap();
    dev.file.differences(before, SECT).is_empty()
}

/// The volume changed in group `ag`'s copy and nowhere else, and that
/// copy is now the primary, byte for byte: what `xfs_repair` writes.
fn only_the_copy_changed(dev: &Volume, before: &FileVolume, ag: u64) {
    dev.flush().unwrap();
    let sector = copy_at(dev, ag) / SECT as u64;
    let changed = dev.file.differences(before, SECT);
    assert!(
        changed.iter().all(|&s| s == sector),
        "the repair changed more than group {ag}'s copy: sectors {changed:?}"
    );
    assert_eq!(
        dev.file.read(sector * SECT as u64, SECT),
        dev.file.read(0, SECT),
        "the copy is not the primary"
    );
}

/// Plan and apply, then check again: how many changes, and what is left.
fn repair(dev: &Volume) -> (usize, Vec<Code>) {
    let fs = mount(dev);
    let access = Exclusive::asserted_by_caller();
    let planned = plan(&fs, &access);
    assert_eq!(planned.status, Status::Ready, "{:?}", planned.refusals);
    let n = apply(&planned, dev.as_ref(), 0, &access).expect("apply");
    let left = fs_xfs::check::check(&mount(dev));
    (n, left.findings.iter().map(|f| f.code).collect())
}

#[test]
fn one_damaged_field_is_rewritten_from_the_primary_and_only_that() {
    let dev = volume();
    damage(&dev, 1, true, |s| {
        s[LOGBLOCKS..LOGBLOCKS + 4].copy_from_slice(&1234u32.to_be_bytes())
    });
    let damaged = image(&dev);
    let codes: Vec<Code> = fs_xfs::check::check(&mount(&dev))
        .findings
        .iter()
        .map(|f| f.code)
        .collect();
    assert_eq!(codes, vec![Code::SbCopyField]);
    assert_eq!(repair(&dev), (1, vec![]));
    only_the_copy_changed(&dev, &damaged, 1);
    // Again: nothing to do, nothing written.
    let repaired = image(&dev);
    assert_eq!(repair(&dev), (0, vec![]));
    assert!(unchanged(&dev, &repaired));
}

#[test]
fn a_copy_that_fails_its_checksum_is_rewritten_and_the_scan_was_complete() {
    let dev = volume();
    damage(&dev, 2, false, |s| s[LOGBLOCKS + 3] ^= 0x10);
    let damaged = image(&dev);
    let report = fs_xfs::check::check(&mount(&dev));
    let codes: Vec<Code> = report.findings.iter().map(|f| f.code).collect();
    assert_eq!(codes, vec![Code::SbCopyUnreadable]);
    assert_eq!(
        report.scan.as_str(),
        "complete",
        "nothing lies under a copy"
    );
    assert_eq!(repair(&dev), (1, vec![]));
    only_the_copy_changed(&dev, &damaged, 2);
}

#[test]
fn a_copy_naming_another_filesystem_or_two_damaged_copies_refuse_and_write_nothing() {
    let other = volume();
    damage(&other, 1, true, |s| s[UUID] ^= 0xff);
    let two = volume();
    damage(&two, 1, true, |s| {
        s[LOGBLOCKS..LOGBLOCKS + 4].copy_from_slice(&1234u32.to_be_bytes())
    });
    damage(&two, 3, false, |s| s[LOGBLOCKS + 3] ^= 0x10);
    for dev in [other, two] {
        let before = image(&dev);
        let fs = mount(&dev);
        let access = Exclusive::asserted_by_caller();
        let planned = plan(&fs, &access);
        assert_eq!(planned.status, Status::Refused, "{:?}", planned.changes);
        assert!(planned.changes.is_empty());
        assert!(apply(&planned, dev.as_ref(), 0, &access).is_err());
        assert!(unchanged(&dev, &before), "a refused plan wrote");
    }
}

#[test]
fn a_plan_made_from_bytes_that_have_changed_since_is_not_applied() {
    let dev = volume();
    damage(&dev, 1, true, |s| {
        s[LOGBLOCKS..LOGBLOCKS + 4].copy_from_slice(&1234u32.to_be_bytes())
    });
    let fs = mount(&dev);
    let access = Exclusive::asserted_by_caller();
    let planned = plan(&fs, &access);
    damage(&dev, 1, true, |s| {
        s[LOGBLOCKS..LOGBLOCKS + 4].copy_from_slice(&999u32.to_be_bytes())
    });
    let before = image(&dev);
    assert!(apply(&planned, dev.as_ref(), 0, &access).is_err());
    assert!(unchanged(&dev, &before), "a stale plan wrote");
}
