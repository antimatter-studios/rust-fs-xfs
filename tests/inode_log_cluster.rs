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
//! The expected values are `xfs_imap`'s arithmetic for this one geometry, worked
//! by hand and written as numbers, so nothing the writer computes (not even the
//! cluster size) is shared with the test.

mod common;

use common::scratch;
use fs_core::{BlockRead, FileDevice};
use fs_xfs::log::{BBSIZE, XLOG_HEADER_MAGIC};
use fs_xfs::mkfs::{self, Options};
use fs_xfs::superblock::Superblock;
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
    let dev = FileDevice::open_rw(&path).expect("open read-write");
    let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
    let (_, core) = fs
        .read_inode_raw(sb.rootino)
        .expect("a core to log; the item's address does not depend on it");

    // 1 KiB blocks of two 512-byte inodes; inode chunks aligned to 32 blocks;
    // 16-block (32 basic-block) clusters. Group 1 starts at block 262,152,
    // basic block 524,304, which is 8 blocks into a cluster counted from the
    // device. Each case: (block in group 1, inode in block) -> xfs_imap's
    // (blkno, len, boffset).
    for ((agbno, index), want) in [
        // The first inode of the chunk at group block 64: cluster 64..80.
        ((64u32, 0u32), (524_304 + 64 * 2, 32u32, 0u32)),
        // Inside that cluster: 5 blocks and 1 inode in, (5 * 2 + 1) * 512.
        ((69, 1), (524_304 + 64 * 2, 32, 5632)),
        // In the chunk's second cluster, 80..96: (3 * 2 + 1) * 512.
        ((83, 1), (524_304 + 80 * 2, 32, 3584)),
    ] {
        let ino = sb.join_ino(1, agbno * 2 + index);
        let lsn = fs.log_inode_core(ino, &core).expect("log the inode");
        let items = logged_items(&path, &sb, lsn);
        let [(logged_ino, blkno, len, boffset)] = items[..] else {
            panic!("expected one inode item in the record, found {items:?}")
        };
        assert_eq!(logged_ino, ino);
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

/// The log as bytes: small, and what a refused change must leave alone.
fn log_bytes(path: &Path, sb: &Superblock) -> Vec<u8> {
    let dev = FileDevice::open(path).expect("open the image");
    let mut log = vec![0u8; (u64::from(sb.logblocks) * u64::from(sb.blocksize)) as usize];
    dev.read_at(sb.fsblock_offset(sb.logstart), &mut log)
        .expect("read the log");
    log
}

/// An inode whose cluster would run past the end of the last, shorter group
/// names a buffer outside the data section. Linux refuses to map it
/// (`xfs_imap`'s bounds check); the driver refuses to log it, before writing.
#[test]
fn an_inode_whose_cluster_runs_past_the_last_group_is_refused_before_writing() {
    // One block short of two whole groups: group 1 is 262,151 blocks long.
    let bytes = (2 * u64::from(AGBLOCKS) - 1) * u64::from(BLOCK);
    let volume = scratch::Volume::empty(SUITE, &format!("{}-short.img", std::process::id()), bytes);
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
    assert_eq!(
        (sb.agblocks, sb.dblocks),
        (AGBLOCKS, 2 * u64::from(AGBLOCKS) - 1),
        "the geometry this test depends on"
    );

    let dev = FileDevice::open_rw(&path).expect("open read-write");
    let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
    let (_, core) = fs.read_inode_raw(sb.rootino).expect("a core to log");
    let before = log_bytes(&path, &sb);

    // Block 262,144 starts a chunk and a 16-block cluster ending at 262,160,
    // nine blocks past the group's end; block 262,151 is past the end itself.
    for agbno in [262_144u32, 262_150, 262_151] {
        let ino = sb.join_ino(1, agbno * 2);
        let err = fs
            .log_inode_core(ino, &core)
            .expect_err("a cluster past the end of the data section must be refused");
        assert!(
            format!("{err}").contains("past the end"),
            "inode {ino} (group 1, block {agbno}): {err}"
        );
        assert!(
            log_bytes(&path, &sb) == before,
            "inode {ino} (group 1, block {agbno}): the refusal wrote to the log"
        );
    }
}
