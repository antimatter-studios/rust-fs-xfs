//! The kernel replays an inode log item for an inode in group 1 of a volume
//! whose groups are not a whole number of inode clusters long (#670).
//!
//! The groups are 262,152 one-KiB blocks, so with 512-byte inodes and 16-block
//! clusters group 1 starts 8 blocks into a cluster counted from the device. An
//! item whose buffer is counted that way straddles two of the clusters Linux
//! reads (`xfs_imap` counts from the group), and recovery reads a range half of
//! which is not inodes. `tests/inode_log_cluster.rs` checks the item's fields
//! against `xfs_imap`'s arithmetic; this has the kernel apply one and
//! `xfs_repair -n` judge the result.
//!
//! The volume is made by this driver's mkfs, the directories in group 1 by the
//! kernel, which spreads new directories over the groups. Every step runs in
//! the fs-linux-test-harness guest; a guest that cannot be reached fails the run.

use crate::common;

use common::{kernel_run, repair, scratch, share};
use fs_core::FileDevice;
use fs_xfs::mkfs::{self, Options};
use fs_xfs::Filesystem;
use std::sync::Arc;

/// Where this suite's scratch volume lives, under `.vm-share/scratch/` (#223).
const SUITE: &str = "inode_log_cluster_kernel";

const AGBLOCKS: u32 = 262_152;
const BLOCK: u32 = 1024;

/// `di_mode` within the inode core, big-endian on disk.
const DI_MODE: usize = 2;
/// The mode to log, distinct from what `mkdir` gives.
const NEW_MODE: u16 = 0o751;
const PERM_BITS: u16 = 0o7777;
/// How many directories the kernel makes, so that some land in group 1.
const DIRS: usize = 8;

#[test]
fn the_kernel_replays_an_inode_logged_in_group_one() {
    assert!(
        share().is_dir(),
        "{} is not there: the fixtures are gitignored and generated, and this test \
         writes its scratch volume beside them. `chore fixtures` builds the set and \
         makes the directory. Tests never skip on a missing fixture.",
        share().display()
    );
    let bytes = 2 * u64::from(AGBLOCKS) * u64::from(BLOCK);
    let volume = scratch::Volume::empty(SUITE, &format!("{}.img", std::process::id()), bytes);
    let path = volume.path().to_path_buf();
    let name = volume.guest();
    let sb = {
        let dev = FileDevice::open_rw(&path).expect("open the image read-write");
        mkfs::format(
            &dev,
            &Options {
                block_size: BLOCK,
                agcount: Some(2),
                ..Options::default()
            },
        )
        .expect("format")
    };
    assert_eq!(sb.agblocks, AGBLOCKS, "the geometry this test depends on");
    let per_cluster = sb.inode_cluster_bytes() / sb.blocksize;
    assert_ne!(
        sb.agblocks % per_cluster,
        0,
        "a group must not be whole clusters"
    );

    // The kernel puts new directories in the groups in turn.
    let made = kernel_run(&format!(
        r#"
        m=$(mktemp -d)
        if mount -o loop {name} "$m"; then
            for i in $(seq 0 {last}); do mkdir "$m/d$i" && echo "INO d$i $(stat -c %i "$m/d$i")"; done
            if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        else
            echo MOUNT_FAILED
            dmesg | tail -8
        fi
        rmdir "$m"
        echo DONE
        "#,
        last = DIRS - 1
    ));
    assert!(
        !made.contains("MOUNT_FAILED") && !made.contains("UMOUNT_FAILED"),
        "the kernel could not make the directories:\n{made}"
    );
    let (dir, ino) = made
        .lines()
        .filter_map(|l| l.strip_prefix("INO "))
        .filter_map(|l| {
            let (dir, ino) = l.split_once(' ')?;
            Some((dir.to_string(), ino.trim().parse::<u64>().ok()?))
        })
        .find(|&(_, ino)| sb.split_ino(ino).0 == 1)
        .unwrap_or_else(|| panic!("the kernel put none of {DIRS} directories in group 1:\n{made}"));

    {
        let dev = FileDevice::open_rw(&path).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        let at = fs.inode_offset(ino).expect("locate the inode");
        let device_counted = at - at % u64::from(sb.inode_cluster_bytes());
        let buffer = fs.inode_buffer(ino).expect("the inode's cluster");
        assert_ne!(
            buffer.blkno * 512,
            device_counted,
            "inode {ino} sits where the two counts agree, so the test would prove nothing"
        );
        let (_, mut raw) = fs.read_inode_raw(ino).expect("read the inode");
        let before = u16::from_be_bytes(raw[DI_MODE..DI_MODE + 2].try_into().unwrap());
        assert_ne!(before & PERM_BITS, NEW_MODE);
        let mode = (before & !PERM_BITS) | NEW_MODE;
        raw[DI_MODE..DI_MODE + 2].copy_from_slice(&mode.to_be_bytes());
        fs.log_inode_core(ino, &raw).expect("log the inode");
    }

    let out = kernel_run(&format!(
        r#"
        dmesg -C >/dev/null 2>&1
        m=$(mktemp -d)
        if mount -o loop {name} "$m"; then
            echo "MODE $(stat -c %a "$m/{dir}")"
            if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        else
            echo MOUNT_FAILED
            dmesg | tail -8
        fi
        rmdir "$m"
        echo "REPAIR_BEGIN"
        xfs_repair -n {name} 2>&1 && echo "REPAIR_RC=0" || echo "REPAIR_RC=$?"
        echo "REPAIR_END"
        echo DONE
        "#
    ));
    assert!(
        !out.contains("MOUNT_FAILED"),
        "the kernel refused the volume replaying the record for inode {ino}:\n{out}"
    );
    assert!(
        !out.contains("UMOUNT_FAILED"),
        "the volume could not be unmounted, so its counters were never written:\n{out}"
    );
    let mode = out
        .lines()
        .find_map(|l| l.strip_prefix("MODE "))
        .unwrap_or_else(|| panic!("the VM did not report a mode:\n{out}"))
        .trim();
    let got = u16::from_str_radix(mode, 8).unwrap_or_else(|_| panic!("unreadable mode {mode:?}"));
    assert_eq!(
        got, NEW_MODE,
        "the kernel did not apply the logged core for inode {ino}:\n{out}"
    );
    repair::assert_agreed(&out, "the volume after the replay");
}
