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

use fs_core::{BlockDevice, BlockRead};
use fs_xfs::Filesystem;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

mod common;
use common::freed_tree_block::shrink_then_reuse;

const BYTES: u64 = 400 * 1024 * 1024;
const SECTOR: usize = 512;

struct Sparse(Mutex<BTreeMap<u64, Box<[u8; SECTOR]>>>);

impl Sparse {
    /// The device as it stands, as a crash would leave it.
    fn crashed(&self) -> Sparse {
        Sparse(Mutex::new(self.0.lock().unwrap().clone()))
    }
}

impl BlockRead for Sparse {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        let sectors = self.0.lock().unwrap();
        let mut done = 0;
        while done < buf.len() {
            let at = offset + done as u64;
            let (sector, within) = (at / SECTOR as u64, (at % SECTOR as u64) as usize);
            let n = (SECTOR - within).min(buf.len() - done);
            match sectors.get(&sector) {
                Some(s) => buf[done..done + n].copy_from_slice(&s[within..within + n]),
                None => buf[done..done + n].fill(0),
            }
            done += n;
        }
        Ok(())
    }
    fn size_bytes(&self) -> u64 {
        BYTES
    }
}

impl BlockDevice for Sparse {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        let mut sectors = self.0.lock().unwrap();
        let mut done = 0;
        while done < buf.len() {
            let at = offset + done as u64;
            let (sector, within) = (at / SECTOR as u64, (at % SECTOR as u64) as usize);
            let n = (SECTOR - within).min(buf.len() - done);
            sectors
                .entry(sector)
                .or_insert_with(|| Box::new([0; SECTOR]))[within..within + n]
                .copy_from_slice(&buf[done..done + n]);
            done += n;
        }
        Ok(())
    }
    fn is_writable(&self) -> bool {
        true
    }
}

#[test]
fn a_file_given_a_block_a_shrunk_tree_freed_reads_back_after_a_crash() {
    let dev = Arc::new(Sparse(Mutex::new(BTreeMap::new())));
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

    // THE CRASH: the device as it stands, never unmounted.
    let crashed = Arc::new(dev.crashed());
    drop(fs);
    let after = Filesystem::mount(crashed as Arc<dyn BlockRead>).expect("mount after the crash");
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
