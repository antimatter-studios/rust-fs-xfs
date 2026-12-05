//! A rename this driver logs must be one the Linux kernel carries out.
//!
//! This is the first change to a *directory* that goes through the log,
//! and the first transaction with two items. Everything about it that
//! could be wrong is wrong quietly: a record with a mis-sized fork, a
//! reused directory cookie or a stale entry count still checksums, is
//! still found, and is still replayed — into a directory that then reads
//! back differently than intended, or not at all.
//!
//! # The shape of the proof
//!
//! The inodes on disk are deliberately not touched. Only the record is
//! written, so:
//!
//! - the old name disappearing and the new one appearing is something
//!   only the replay could have done;
//! - the renamed file keeping its **inode number** is what separates a
//!   rename from a delete and a create;
//! - the untouched sibling still being there is what catches a fork
//!   rebuilt from the wrong entries;
//! - and `xfs_repair` afterwards is what catches a directory that reads
//!   correctly and is structurally wrong anyway.
//!
//! Fixtures are gitignored and generated. Build them with
//! `chore fixtures -- log`; the image is built on every run, so one that
//! is not there fails rather than quietly leaving the rename unjudged.

use fs_core::FileDevice;
use fs_xfs::Filesystem;
use std::path::Path;
use std::sync::Arc;

mod common;
use common::{fixture, kernel_run, repair, scratch, times};

/// Where this suite's scratch volumes live: under
/// `.vm-share/scratch/`, not beside the fixtures another suite is
/// reading while this one writes (#223).
const SUITE: &str = "rename_oracle";

/// A directory small enough to live inside its inode, built by the
/// fixture script with two equal-length names.
const DIR: &str = "/sf";

/// The inode a name resolves to, and the directory's own inode.
fn inodes_of(img: &Path, name: &str) -> (u64, u64) {
    let fs = Filesystem::mount(Arc::new(FileDevice::open(img).expect("open"))).expect("mount");
    let dir = fs.lookup_path(DIR).expect("find the directory");
    let entry = fs
        .lookup_path(&format!("{DIR}/{name}"))
        .unwrap_or_else(|e| panic!("{DIR}/{name}: {e}"));
    (dir.ino, entry.ino)
}

#[test]
fn the_kernel_carries_out_a_rename_this_driver_logged() {
    let source = fixture("xfslog-b4096-i512.img");
    let scratch = scratch::Volume::copy_of(SUITE, &source, "xfs-rename.img");
    let img = scratch.path();

    let (dir_ino, moved_ino) = inodes_of(img, "aaaa");
    // The moved file's contents do not change, so neither does its mtime.
    let moved_mtime = {
        let fs = Filesystem::mount(Arc::new(FileDevice::open(img).expect("open"))).expect("mount");
        fs.read_inode(moved_ino).expect("the file").mtime.sec
    };

    let before = times::unix_now();
    {
        let dev = FileDevice::open_rw(img).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        let lsn = fs
            .rename_in_directory(dir_ino, b"aaaa", b"cccc")
            .expect("the rename must be accepted");
        assert_ne!(lsn, 0, "a record must be given a sequence number");
    }
    let after = times::unix_now();

    // NOTHING BUT THE LOG HAS CHANGED, and a read-only mount replays it
    // in memory (#90): the new name is there and the old one is not,
    // before the kernel has seen any of it.
    {
        let dev = FileDevice::open(img).expect("open read-only");
        let fs = Filesystem::mount(Arc::new(dev))
            .expect("a volume whose log holds a record mounts, replaying it");
        let (dir, raw) = fs.read_inode_raw(dir_ino).expect("the directory");
        let names: Vec<String> = fs
            .read_dir(&dir, &raw)
            .expect("the directory's entries")
            .iter()
            .map(|e| String::from_utf8_lossy(&e.name).to_string())
            .collect();
        assert!(
            names.iter().any(|n| n == "cccc") && !names.iter().any(|n| n == "aaaa"),
            "replaying the rename in memory left {names:?}"
        );
    }

    let script = format!(
        r#"
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp --reflink=auto --sparse=always -- {source} "$img"
        dmesg -C >/dev/null 2>&1
        m=$(mktemp -d)
        if mount -o loop,nouuid "$img" "$m"; then
            echo "NAMES $(ls "$m/sf" | sort | tr '\n' ' ')"
            echo "INO $(stat -c %i "$m/sf/cccc" 2>/dev/null || echo none)"
            {dir_times}
            {moved_times}
            # RETRIED ONCE. A busy unmount under a loaded runner is
            # ordinary and clears in a moment; one that does not is the
            # failure worth reporting, because the kernel writes the
            # summary counters at unmount and nothing else does.
            if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        else
            echo "MOUNT_FAILED"
            dmesg | tail -8
        fi
        rmdir "$m" 2>/dev/null
        echo "REPAIR_BEGIN"
        xfs_repair -n "$img" 2>&1 && echo "REPAIR_RC=0" || echo "REPAIR_RC=$?"
        echo "REPAIR_END"
        rm -f "$img"
        echo "DONE"
        echo DONE
        "#,
        source = scratch.guest(),
        dir_times = times::stat_line("DIR_TIMES", r#""$m/sf""#),
        moved_times = times::stat_line("MOVED_TIMES", r#""$m/sf/cccc""#),
    );
    // The replay always happens in the harness guest, so the rename is
    // always put to the kernel.
    let out = kernel_run(&script);

    assert!(
        !out.contains("MOUNT_FAILED"),
        "the kernel refused the filesystem after the rename was logged:\n{out}"
    );
    assert!(
        !out.contains("UMOUNT_FAILED"),
        "the volume could not be unmounted, so the summary counters were never \
         written back to it. `xfs_repair` reports `sb_fdblocks N, counted N-1` for \
         exactly that -- the free-block count it disagrees about is the one the \
         unmount never wrote, not one this driver got wrong:\n{out}"
    );

    let names = out
        .lines()
        .find_map(|l| l.strip_prefix("NAMES "))
        .unwrap_or_else(|| panic!("the VM did not list the directory:\n{out}"))
        .trim();
    assert_eq!(
        names, "bbbb cccc",
        "the directory should hold the renamed entry and its untouched sibling\n{out}"
    );

    // A delete followed by a create would satisfy the listing and not
    // this: a rename keeps the file it names.
    let ino = out
        .lines()
        .find_map(|l| l.strip_prefix("INO "))
        .unwrap_or_else(|| panic!("the VM did not report an inode:\n{out}"))
        .trim();
    assert_eq!(
        ino,
        moved_ino.to_string(),
        "the new name should resolve to the inode the old name did\n{out}"
    );

    // THE TIMES MOVED AS THE KERNEL'S `xfs_rename` MOVES THEM (#279): the
    // directory's mtime and ctime, and the renamed inode's ctime alone.
    times::assert_changed_between(
        &out,
        "DIR_TIMES",
        before,
        after,
        "the directory an entry was renamed in",
    );
    let (mtime, ctime) = times::reported(&out, "MOVED_TIMES");
    assert!(
        (before..=after).contains(&ctime),
        "the renamed file's ctime is {ctime}, not the time of the rename \
         ({before}..={after})\n{out}"
    );
    assert_eq!(
        mtime, moved_mtime,
        "a rename does not change a file's contents, so its mtime must not move\n{out}"
    );

    repair::assert_agreed(&out, "the filesystem after the rename");
}

/// Renaming onto a name that is taken must be refused, and must leave
/// the log alone — a partially built record would be replayed.
#[test]
fn a_name_that_is_taken_is_refused() {
    let source = fixture("xfslog-b4096-i512.img");
    let scratch = scratch::Volume::copy_of(SUITE, &source, "xfs-rename-taken.img");
    let img = scratch.path();
    let (dir_ino, _) = inodes_of(img, "aaaa");

    let dev = FileDevice::open_rw(img).expect("open read-write");
    let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
    let err = fs
        .rename_in_directory(dir_ino, b"aaaa", b"bbbb")
        .expect_err("renaming onto an existing name must be refused");
    assert!(matches!(err, fs_xfs::Error::AlreadyExists), "got {err}");
    drop(fs);

    // Refusing has to mean nothing was written. If a record went in
    // anyway, this mount reports the log as dirty.
    let dev = FileDevice::open(img).expect("open read-only");
    Filesystem::mount(Arc::new(dev)).expect("a refused rename must leave the log clean");
}

/// A name that is not there is not found, rather than being invented.
#[test]
fn a_name_that_is_not_there_is_refused() {
    let source = fixture("xfslog-b4096-i512.img");
    let scratch = scratch::Volume::copy_of(SUITE, &source, "xfs-rename-missing.img");
    let img = scratch.path();
    let (dir_ino, _) = inodes_of(img, "aaaa");

    let dev = FileDevice::open_rw(img).expect("open read-write");
    let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
    let err = fs
        .rename_in_directory(dir_ino, b"nothing", b"cccc")
        .expect_err("renaming a name that is not there must be refused");
    assert!(matches!(err, fs_xfs::Error::NotFound), "got {err}");
}

/// A directory past short form is renamed in, now that a directory in
/// blocks is laid out again (#366): the new name finds the same inode, the
/// old one is gone, and the log replays to that. What the kernel and
/// `xfs_repair` make of a rename in leaf form is
/// `tests/leaf_directories_oracle.rs`.
#[test]
fn a_directory_past_short_form_is_renamed_in() {
    let source = fixture("xfslog-b4096-i512.img");
    let scratch = scratch::Volume::copy_of(SUITE, &source, "xfs-rename-big.img");
    let img = scratch.path();

    let (big, moved) = {
        let dev = FileDevice::open_rw(img).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        // `/logged` holds 200 entries, far past what an inode carries.
        let big = fs.lookup_path("/logged").expect("find the directory").ino;
        let moved = fs.lookup_path("/logged/f1").expect("f1").ino;
        fs.rename_in_directory(big, b"f1", b"f9999")
            .expect("a rename in a directory outside the inode");
        (big, moved)
    };
    // A read mount replays what was logged.
    let fs = Filesystem::mount(Arc::new(FileDevice::open(img).expect("open"))).expect("mount");
    let (dir, raw) = fs.read_inode_raw(big).expect("the directory");
    assert_eq!(
        fs.lookup(&dir, &raw, b"f9999").expect("the new name").ino,
        moved
    );
    assert!(matches!(
        fs.lookup(&dir, &raw, b"f1"),
        Err(fs_xfs::Error::NotFound)
    ));
}

/// A read-only mount refuses before reading anything.
#[test]
fn a_read_only_mount_refuses_to_rename() {
    let source = fixture("xfslog-b4096-i512.img");
    let scratch = scratch::Volume::copy_of(SUITE, &source, "xfs-rename-ro.img");
    let img = scratch.path();
    let (dir_ino, _) = inodes_of(img, "aaaa");

    let dev = FileDevice::open(img).expect("open read-only");
    let fs = Filesystem::mount(Arc::new(dev)).expect("mount read-only");
    let err = fs
        .rename_in_directory(dir_ino, b"aaaa", b"cccc")
        .expect_err("a read-only mount must refuse");
    assert!(matches!(err, fs_xfs::Error::ReadOnly), "got {err}");
}
