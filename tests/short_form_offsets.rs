//! A short-form directory goes on taking names after its entry offsets
//! have run out (#763).
//!
//! Every entry of a short-form directory carries a two-byte offset, and a
//! new entry's is past every live one's. Nothing gave the offsets back, so
//! enough renames of one entry took the next offset past 65535, and every
//! create and rename in that directory was refused from then on.
//!
//! They had gone wrong long before that. The offsets are the places the
//! entries would have in the block the directory becomes, so they must
//! increase through the list and leave that block room for its index. Past
//! that, `xfs_repair` reports "offsets too high" and the kernel refuses to
//! read the directory at all.
//!
//! These cases need no tool and no fixture. What the kernel and
//! `xfs_repair` make of the same volume is
//! `tests/short_form_offsets_oracle.rs`.

use crate::common::{unsynced::UnsyncedFile, volume::FileVolume};
use fs_core::BlockDevice;
use fs_xfs::{inode::Format, Filesystem};
use std::sync::Arc;

const BYTES: u64 = 300 * 1024 * 1024;

/// More renames than a 250-byte name's offsets last for: each takes 264
/// bytes of a 65536-byte range.
const RENAMES: usize = 260;

/// The 250-byte name the entry has after `n` renames.
fn long_name(n: usize) -> Vec<u8> {
    format!("{n:0>250}").into_bytes()
}

fn filesystem() -> (FileVolume, Filesystem) {
    let volume = FileVolume::new("short_form_offsets", BYTES);
    let dev = volume.device();
    fs_xfs::mkfs::format(dev.as_ref(), &fs_xfs::mkfs::Options::default()).expect("mkfs");
    // Hundreds of commits, and none of them is about durability.
    let dev = UnsyncedFile::open(volume.path().to_str().expect("a path in UTF-8"));
    let fs = Filesystem::mount_rw(Arc::new(dev) as Arc<dyn BlockDevice>).expect("mount_rw");
    (volume, fs)
}

/// Each entry's name, inode and offset, in the order the directory lists
/// them.
fn entries(fs: &Filesystem, dir: u64) -> Vec<(Vec<u8>, u64, u32)> {
    let (inode, raw) = fs.read_inode_raw(dir).expect("the directory");
    fs.read_dir(&inode, &raw)
        .expect("its entries")
        .into_iter()
        .filter(|e| e.name != b"." && e.name != b"..")
        .map(|e| (e.name, e.ino, e.offset))
        .collect()
}

/// Where an entry of `namelen` bytes ends in a directory block, from its
/// start: inode number, length byte, name, file type and two-byte tag,
/// rounded up to eight.
fn span(namelen: usize) -> u32 {
    ((8 + 1 + namelen + 1 + 2).div_ceil(8) * 8) as u32
}

/// The offsets are ones a 4096-byte directory block could have: no two
/// entries overlap, they increase through the list, and the last ends
/// before the index, which is eight bytes for each entry, `.` and `..`
/// included, and an eight-byte tail.
fn assert_offsets_fit_a_block(entries: &[(Vec<u8>, u64, u32)], when: &str) {
    let places: Vec<(u32, u32)> = entries
        .iter()
        .map(|e| (e.2, e.2 + span(e.0.len())))
        .collect();
    assert!(
        places.windows(2).all(|w| w[0].1 <= w[1].0),
        "{when}: the entries' places overlap or do not increase: {places:x?}"
    );
    let index = 4096 - 8 - 8 * (entries.len() as u32 + 2);
    assert!(
        places.iter().all(|p| p.0 >= 0x60 && p.1 <= index),
        "{when}: a place is outside 0x60..{index:#x}: {places:x?}"
    );
}

/// Rename one entry with `rename` until its offsets have run out, beside
/// a `keep` and a `tail` that never move, then create in the directory.
fn renamed_until_the_offsets_run_out(rename: impl Fn(&Filesystem, u64, &[u8], &[u8])) {
    let (volume, fs) = filesystem();
    let root = fs.superblock().rootino;
    let (dir, _) = fs.create_directory(root, b"d", 0o040755).expect("mkdir");
    let (keep, _) = fs.create_file(dir, b"keep", 0o100644).expect("keep");
    let (moved, _) = fs
        .create_file(dir, &long_name(0), 0o100644)
        .expect("the entry to rename");
    let (tail, _) = fs.create_file(dir, b"tail", 0o100644).expect("tail");
    for n in 1..=RENAMES {
        rename(&fs, dir, &long_name(n - 1), &long_name(n));
    }
    let (new, _) = fs
        .create_file(dir, b"new", 0o100644)
        .expect("a create after the offsets ran out");

    let check = |fs: &Filesystem, when: &str| {
        assert_eq!(
            fs.read_inode(dir).expect("the directory").format,
            Format::Local,
            "{when}: the directory left short form, so its offsets were never tried"
        );
        let listed = entries(fs, dir);
        assert_offsets_fit_a_block(&listed, when);
        let mut names: Vec<(Vec<u8>, u64)> = listed.into_iter().map(|e| (e.0, e.1)).collect();
        names.sort();
        let mut want = [
            (b"keep".to_vec(), keep),
            (long_name(RENAMES), moved),
            (b"tail".to_vec(), tail),
            (b"new".to_vec(), new),
        ];
        want.sort();
        assert_eq!(names, want, "{when}");
    };
    check(&fs, "on the mount that made the changes");
    drop(fs);
    let again = Filesystem::mount(volume.read_only() as Arc<dyn BlockDevice>).expect("remount");
    check(&again, "after a remount");
}

#[test]
fn a_directory_renamed_in_until_its_offsets_run_out_takes_a_new_name() {
    renamed_until_the_offsets_run_out(|fs, dir, from, to| {
        fs.rename_in_directory(dir, from, to)
            .unwrap_or_else(|e| panic!("rename to {}: {e}", String::from_utf8_lossy(&to[240..])));
    });
}

/// The general rename builds the directory another way, from the same
/// offsets.
#[test]
fn the_general_rename_does_not_run_out_of_offsets_either() {
    renamed_until_the_offsets_run_out(|fs, dir, from, to| {
        fs.rename(dir, from, dir, to)
            .unwrap_or_else(|e| panic!("rename to {}: {e}", String::from_utf8_lossy(&to[240..])));
    });
}

/// The offsets are ones the kernel accepts after every rename, not only
/// after the last.
#[test]
fn every_rename_leaves_offsets_a_block_could_have() {
    let (_volume, fs) = filesystem();
    let root = fs.superblock().rootino;
    let (dir, _) = fs.create_directory(root, b"d", 0o040755).expect("mkdir");
    fs.create_file(dir, &long_name(0), 0o100644)
        .expect("the entry to rename");
    fs.create_file(dir, b"tail", 0o100644).expect("tail");
    for n in 1..=40 {
        fs.rename_in_directory(dir, &long_name(n - 1), &long_name(n))
            .expect("rename");
        assert_offsets_fit_a_block(&entries(&fs, dir), &format!("after {n} renames"));
    }
}
