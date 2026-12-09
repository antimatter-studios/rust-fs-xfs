//! The kernel's recovery leaves a file given a block a shrunk tree freed as
//! it was written (#664).
//!
//! `mkfs.xfs -b size=1024 -d agcount=2` makes the volume in the guest. This
//! driver grows the free-inode tree to two levels, shrinks it, and writes
//! files until one is given the block that was its root
//! (`tests/common/freed_tree_block.rs`). Nothing is unmounted: the volume is
//! left as a crash leaves it, with the record that logged that block as a
//! tree node still in the log.
//!
//! The kernel mounts a copy, which replays the log. The file must read back
//! as written: the shrink's record cancelled the block, so the kernel's
//! `xlog_recover_buf_commit_pass2` skips the older node. `xfs_repair -n`
//! must then call the replayed volume clean. What this driver's own
//! recovery makes of it is `tests/freed_tree_block_reuse.rs`.

use crate::common;

use common::freed_tree_block::shrink_then_reuse;
use common::unsynced::UnsyncedFile;
use common::{kernel_run, repair, scratch};
use fs_core::BlockDevice;
use fs_xfs::Filesystem;
use std::sync::Arc;

const SUITE: &str = "freed_tree_block_reuse_oracle";

#[test]
fn the_kernel_replays_no_freed_tree_node_over_a_files_data() {
    let pid = std::process::id();
    let volume = scratch::Volume::empty(SUITE, &format!("crashed-{pid}.img"), 300 * 1024 * 1024);
    let image = volume.guest();
    let built = kernel_run(&format!(
        r#"
        mkfs.xfs -q -f -b size=1024 -d agcount=2 {image} 2>&1 && echo MKFS_OK
        echo DONE
        "#
    ));
    assert!(built.contains("MKFS_OK"), "mkfs.xfs failed:\n{built}");

    // The driver flushes after every record; the guest reads the finished
    // volume through the host's page cache, so the flushes are counted and
    // the volume flushed once, as a crash after the last record leaves it.
    let landed = {
        let dev = Arc::new(UnsyncedFile::open(volume.path().to_str().unwrap()));
        let fs = Filesystem::mount_rw(dev.clone() as Arc<dyn BlockDevice>).expect("mount_rw");
        let landed = shrink_then_reuse(&fs);
        assert!(dev.requested() > 0, "the driver asked for no flush");
        dev.flush_for_real();
        landed
    };

    // What the file was written with, beside the volume, for `cmp`.
    let expected = scratch::dir(SUITE).join(format!("expected-{pid}.bin"));
    std::fs::write(&expected, &landed.body).expect("write the expected bytes");
    let expected_guest = scratch::guest_path(&expected);

    let out = kernel_run(&format!(
        r#"
        img=$(mktemp -u /tmp/oracle-XXXXXX.img)
        cp --sparse=always {image} "$img"
        m=$(mktemp -d)
        if mount -o loop,nouuid "$img" "$m"; then
            if cmp -s {expected_guest} "$m/{path}"; then
                echo FILE_AS_WRITTEN
            else
                echo "FILE_DIFFERS $(od -An -tx1 -N16 "$m/{path}" | tr -s ' ')"
            fi
            umount "$m" || echo UMOUNT_FAILED
        else
            echo MOUNT_FAILED
            dmesg | tail -12
        fi
        rmdir "$m" 2>/dev/null
        echo "REPAIR_BEGIN"
        xfs_repair -n "$img" 2>&1 && echo "REPAIR_RC=0" || echo "REPAIR_RC=$?"
        echo "REPAIR_END"
        rm -f "$img"
        echo DONE
        "#,
        path = landed.path,
    ));
    let _ = std::fs::remove_file(&expected);
    assert!(
        !out.contains("MOUNT_FAILED"),
        "the kernel refused the volume:\n{out}"
    );
    assert!(
        out.contains("FILE_AS_WRITTEN"),
        "after the kernel's recovery, {} on block {} does not read as written \
         (first bytes {:02x?}):\n{out}",
        landed.path,
        landed.block,
        &landed.body[..16]
    );
    repair::assert_agreed(&out, "a crash after a freed tree block was given to a file");
}
