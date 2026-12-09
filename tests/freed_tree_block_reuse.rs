//! A block a group's tree gives back is cancelled in that record, so a file
//! given it later keeps its bytes through recovery (#664).
//!
//! The record that grew a tree logged the new block as a tree node. When the
//! tree shrinks the block goes back to free space, and a later file can be
//! given it and have its data written there in place. If the volume stops
//! before the log's tail passes the record that grew the tree, recovery
//! replays that node over the file's data -- unless the shrink logged a
//! buffer item with `XFS_BLF_CANCEL` for the block, as the kernel's
//! `xfs_btree_free_block` does through `xfs_trans_binval`.
//!
//! The inode trees are the ones whose blocks go back to free space here; the
//! free-space and reverse-mapping trees give theirs to the group's free list.
//! The steps are `tests/common/freed_tree_block.rs`.
//!
//! These cases need no tool and no fixture: the volume is made by this
//! crate's own `mkfs` on an in-memory device, and the crash is that device's
//! bytes copied without an unmount. What the kernel's recovery makes of the
//! same log is `tests/freed_tree_block_reuse_oracle.rs`.

use crate::common::volume::FileVolume;
use fs_core::{BlockDevice, BlockRead};
use fs_xfs::Filesystem;
use std::sync::Arc;

use crate::common;
use common::freed_tree_block::shrink_then_reuse;

const BYTES: u64 = 400 * 1024 * 1024;

#[test]
fn a_file_given_a_block_a_shrunk_tree_freed_reads_back_after_a_crash() {
    let volume = FileVolume::new("freed-tree-block-reuse", BYTES);
    let dev = volume.device();
    let options = fs_xfs::mkfs::Options {
        block_size: 1024,
        agcount: Some(1),
        ..fs_xfs::mkfs::Options::default()
    };
    fs_xfs::mkfs::format(dev.as_ref(), &options).expect("mkfs");
    let fs = Filesystem::mount_rw(dev.clone() as Arc<dyn BlockDevice>).expect("mount_rw");
    let landed = shrink_then_reuse(&fs);
    let (inode, raw) = fs.read_inode_raw(landed.ino).expect("inode");
    let live = fs.read_file(&inode, &raw).expect("read");

    // THE CRASH: the volume as it stands, never unmounted.
    let crashed = volume.snapshot();
    drop(fs);
    let after =
        Filesystem::mount(crashed.device() as Arc<dyn BlockRead>).expect("mount after the crash");
    let (inode, raw) = after
        .read_inode_raw(landed.ino)
        .expect("inode after recovery");
    let recovered = after.read_file(&inode, &raw).expect("read after recovery");

    let head = |bytes: &[u8]| format!("{:02x?}", &bytes[..16.min(bytes.len())]);
    assert!(
        live == landed.body && recovered == landed.body,
        "{} on block {}, written as {}: the mount that wrote it reads {}, \
         and recovery after a crash reads {}",
        landed.path,
        landed.block,
        head(&landed.body),
        head(&live),
        head(&recovered),
    );
}
