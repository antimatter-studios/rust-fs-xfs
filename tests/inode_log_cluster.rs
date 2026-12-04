//! An inode log item names the cluster Linux reads for that inode, in every
//! allocation group (#670).
//!
//! A logged inode does not carry its own address. It names a cluster buffer
//! (`ilf_blkno`, `ilf_len`) and the inode's offset inside it (`ilf_boffset`),
//! and recovery reads that range as one buffer and applies the change at the
//! offset. Linux finds the cluster with `xfs_imap`, which counts it from the
//! start of the inode's allocation group: the chunk start (the inode's block
//! masked to `sb_inoalignmt`), then whole clusters from there.
//!
//! Counting from the start of the device gives the same answer only while every
//! group is a whole number of clusters long. This volume is not: two groups of
//! 262,152 one-KiB blocks, with 512-byte inodes and so 16-block clusters, leaves
//! group 1 starting 8 blocks into a device-aligned cluster. An item counted from
//! the device names a buffer straddling two of Linux's clusters, with an offset
//! from the wrong start.
//!
//! The expected values are `xfs_imap`'s arithmetic written out here, not taken
//! from the driver, so the test does not agree with itself.

mod common;

use common::scratch;
use fs_core::{BlockRead, FileDevice};
use fs_xfs::log::{BBSIZE, XLOG_HEADER_MAGIC};
use fs_xfs::mkfs::{self, Options};
use fs_xfs::superblock::{version_flags, Superblock};
use fs_xfs::Filesystem;
use std::path::Path;
use std::sync::Arc;

/// Where this suite's scratch volume lives, under `.vm-share/scratch/` (#223).
const SUITE: &str = "inode_log_cluster";

/// Blocks per group: 262,144 + 8, so not a multiple of a 16-block cluster.
const AGBLOCKS: u32 = 262_152;
const BLOCK: u32 = 1024;

/// `XFS_LI_INODE`, little-endian, at the start of the item.
const XFS_LI_INODE: u16 = 0x123b;
/// `sizeof(xfs_inode_log_format)`.
const INODE_LOG_FORMAT_SIZE: usize = 56;

fn be32(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}
fn le16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(b[i..i + 2].try_into().unwrap())
}
fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn le64(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

/// `(ilf_ino, ilf_blkno, ilf_len, ilf_boffset)` of every inode item in the
/// record the log write returned `lsn` for. Reads that record only.
fn logged_items(path: &Path, sb: &Superblock, lsn: u64) -> Vec<(u64, u64, u32, u32)> {
    let dev = FileDevice::open(path).expect("open the image");
    let at = sb.fsblock_offset(sb.logstart) + (lsn & 0xffff_ffff) * BBSIZE as u64;
    let mut header = vec![0u8; BBSIZE];
    dev.read_at(at, &mut header)
        .expect("read the record header");
    assert_eq!(be32(&header, 0), XLOG_HEADER_MAGIC, "no record at {lsn:#x}");
    let h_len = be32(&header, 12) as usize;
    let padded = h_len.div_ceil(BBSIZE) * BBSIZE;
    let mut payload = vec![0u8; padded];
    dev.read_at(at + BBSIZE as u64, &mut payload)
        .expect("read the record");
    // Undo the cycle stamp: each payload block's first word is in the header.
    for k in 0..(padded / BBSIZE).min(64) {
        payload[k * BBSIZE..k * BBSIZE + 4].copy_from_slice(&header[44 + k * 4..48 + k * 4]);
    }
    payload.truncate(h_len);

    let mut found = Vec::new();
    let mut o = 0usize;
    while o + 12 <= payload.len() {
        let oplen = be32(&payload, o + 4) as usize;
        let body = o + 12;
        assert!(
            body + oplen <= payload.len(),
            "an operation runs off the record"
        );
        if oplen == INODE_LOG_FORMAT_SIZE && le16(&payload, body) == XFS_LI_INODE {
            found.push((
                le64(&payload, body + 16),
                le64(&payload, body + 40),
                le32(&payload, body + 48),
                le32(&payload, body + 52),
            ));
        }
        o = body + oplen;
    }
    found
}

/// `xfs_imap` for an aligned volume: the inode's cluster as
/// `(blkno, len, boffset)` in basic blocks and bytes.
fn xfs_imap(sb: &Superblock, ino: u64) -> (u64, u32, u32) {
    let (agno, agbno, index) = sb.split_ino(ino);
    let cluster_bytes = sb.inode_cluster_bytes();
    let blks_per_cluster = cluster_bytes / sb.blocksize;
    assert!(
        sb.versionnum & version_flags::ALIGNBIT != 0 && sb.inoalignmt >= blks_per_cluster,
        "this follows the aligned branch of xfs_imap only"
    );
    let offset_agbno = agbno & (sb.inoalignmt - 1);
    let chunk_agbno = agbno - offset_agbno;
    let cluster_agbno = chunk_agbno + offset_agbno / blks_per_cluster * blks_per_cluster;
    let inopblock = sb.blocksize / u32::from(sb.inodesize);
    let offset = ((agbno - cluster_agbno) * inopblock + index) * u32::from(sb.inodesize);
    // XFS_AGB_TO_DADDR
    let daddr = (u64::from(agno) * u64::from(sb.agblocks) + u64::from(cluster_agbno))
        * u64::from(sb.blocksize)
        / BBSIZE as u64;
    (daddr, cluster_bytes / BBSIZE as u32, offset)
}

#[test]
fn an_inode_in_group_one_is_logged_against_the_cluster_xfs_imap_reads() {
    let bytes = 2 * u64::from(AGBLOCKS) * u64::from(BLOCK);
    let volume = scratch::Volume::empty(SUITE, &format!("{}.img", std::process::id()), bytes);
    let path = volume.path().to_path_buf();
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
        "a group a whole number of clusters long cannot tell the two counts apart"
    );

    let dev = FileDevice::open_rw(&path).expect("open read-write");
    let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
    let (_, core) = fs
        .read_inode_raw(sb.rootino)
        .expect("a core to log; the item's address does not depend on it");

    let inopblock = sb.blocksize / u32::from(sb.inodesize);
    // Group 1: the first inode of an aligned chunk, an inode inside its first
    // cluster, and one in its second cluster.
    for (agbno, index) in [(64u32, 0u32), (64 + 5, 1), (64 + per_cluster + 3, 1)] {
        let ino = sb.join_ino(1, agbno * inopblock + index);
        let lsn = fs.log_inode_core(ino, &core).expect("log the inode");
        let items = logged_items(&path, &sb, lsn);
        let [(logged_ino, blkno, len, boffset)] = items[..] else {
            panic!("expected one inode item in the record, found {items:?}")
        };
        assert_eq!(logged_ino, ino);
        let want = xfs_imap(&sb, ino);
        assert_eq!(
            (blkno, len, boffset),
            want,
            "inode {ino} (group 1, block {agbno}): logged cluster (blkno, len, boffset) \
             differs from xfs_imap's"
        );
        assert_eq!(
            blkno * BBSIZE as u64 + u64::from(boffset),
            fs.inode_offset(ino).expect("the inode's address"),
            "the buffer and the offset within it must add back up to the inode"
        );
    }
}
