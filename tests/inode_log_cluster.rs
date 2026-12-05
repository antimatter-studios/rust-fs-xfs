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

use common::{image, scratch};
use fs_core::{BlockDevice, BlockRead, FileDevice};
use fs_xfs::log::{BBSIZE, XLOG_HEADER_MAGIC};
use fs_xfs::mkfs::{self, Options};
use fs_xfs::superblock::{version_flags, Superblock};
use fs_xfs::Filesystem;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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

/// Clear the superblock's inode-alignment bit, so every chunk is looked up
/// in the inode B+tree, as on `mkfs.xfs -i align=0`.
fn clear_align_bit(dev: &dyn BlockDevice, sb: &Superblock) {
    let mut primary = vec![0u8; usize::from(sb.sectsize)];
    dev.read_at(0, &mut primary).expect("read the superblock");
    let versionnum = u16::from_be_bytes([primary[100], primary[101]]) & !version_flags::ALIGNBIT;
    primary[100..102].copy_from_slice(&versionnum.to_be_bytes());
    fs_xfs::super_write::stamp_crc(&mut primary);
    dev.write_at(0, &primary).expect("write the superblock");
}

/// Group 0's `agi_root` and `agi_level`, after magic, version, sequence,
/// length and count.
fn inode_tree_root(dev: &dyn BlockRead, sb: &Superblock) -> (u32, u32) {
    let sector = u64::from(sb.sectsize);
    let mut agi = vec![0u8; sb.sectsize as usize];
    dev.read_at(2 * sector, &mut agi).expect("read the AGI");
    (be32(&agi, 20), be32(&agi, 24))
}

/// A sparse in-memory device that counts the reads made through it: the
/// volume below is made and filled thousands of times over, which on a file
/// costs a minute of syncs and here costs none.
struct Counted(Mutex<BTreeMap<u64, Box<[u8; 512]>>>, AtomicU64);

const VOLUME: u64 = 300 * 1024 * 1024;

impl BlockRead for Counted {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.1.fetch_add(1, Ordering::Relaxed);
        let sectors = self.0.lock().unwrap();
        for (i, byte) in buf.iter_mut().enumerate() {
            let at = offset + i as u64;
            *byte = sectors
                .get(&(at / 512))
                .map_or(0, |s| s[(at % 512) as usize]);
        }
        Ok(())
    }
    fn size_bytes(&self) -> u64 {
        VOLUME
    }
}

impl BlockDevice for Counted {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        let mut sectors = self.0.lock().unwrap();
        for (i, &byte) in buf.iter().enumerate() {
            let at = offset + i as u64;
            sectors
                .entry(at / 512)
                .or_insert_with(|| Box::new([0; 512]))[(at % 512) as usize] = byte;
        }
        Ok(())
    }
    fn is_writable(&self) -> bool {
        true
    }
}

/// On a volume without the inode alignment, the cluster of a logged inode is
/// found by reading the AGI and one path of the inode B+tree, root to leaf,
/// not the whole of both inode trees (#676). Here the tree is two levels deep
/// (4,000 inodes on 1 KiB blocks, 60 chunks to a leaf), and every answer is
/// the one the alignment gives on the same volume before its bit is cleared.
/// At most: what a cache above the device holds is not read again, and
/// the exact count is `log_write`'s unit test on a three-level tree.
#[test]
fn an_unaligned_inode_is_found_by_reading_one_path_of_the_inode_tree() {
    let dev = Arc::new(Counted(Mutex::new(BTreeMap::new()), AtomicU64::new(0)));
    let options = Options {
        block_size: BLOCK,
        agcount: Some(1),
        ..Options::default()
    };
    let sb = mkfs::format(dev.as_ref(), &options).expect("format");
    let aligned: Vec<_> = {
        let fs = Filesystem::mount_rw(dev.clone() as Arc<dyn BlockDevice>).expect("mount rw");
        let inos: Vec<u64> = (0..4000)
            .map(|i| {
                fs.create_file(sb.rootino, format!("f{i}").as_bytes(), 0o644)
                    .expect("create")
                    .0
            })
            .collect();
        let found = inos
            .iter()
            .step_by(97)
            .map(|&ino| (ino, fs.inode_buffer(ino).expect("the aligned cluster")))
            .collect();
        fs.unmount().expect("unmount");
        found
    };
    clear_align_bit(dev.as_ref(), &sb);
    let (_, levels) = inode_tree_root(dev.as_ref(), &sb);
    assert_eq!(levels, 2, "the inode B+tree this test depends on");

    let fs = Filesystem::mount(dev.clone() as Arc<dyn BlockRead>).expect("mount");
    assert!(aligned.len() > 40);
    for (ino, want) in aligned {
        dev.1.store(0, Ordering::Relaxed);
        let got = fs.inode_buffer(ino).expect("the looked-up cluster");
        assert_eq!(got, want, "inode {ino}");
        let reads = dev.1.load(Ordering::Relaxed);
        assert!(
            reads <= 1 + u64::from(levels),
            "inode {ino}: {reads} reads, more than the AGI and one block per level"
        );
    }
}

/// A write whose inode's cluster cannot be found writes nothing, not even the
/// file's data (#674 review). On a volume without the inode alignment the
/// chunk comes from the inode B+tree, and here that tree's root is broken,
/// so the lookup refuses. Both write paths put the file's bytes on the device
/// before the record; the refusal has to come first.
#[test]
fn a_write_whose_inode_cluster_cannot_be_found_leaves_the_image_unchanged() {
    let volume = scratch::Volume::empty(
        SUITE,
        &format!("{}-unaligned.img", std::process::id()),
        300 * 1024 * 1024,
    );
    let path = volume.path().to_path_buf();
    let sb = {
        let dev = FileDevice::open_rw(&path).expect("open the image read-write");
        mkfs::format(&dev, &Options::default()).expect("format")
    };
    let (empty, grown) = {
        let dev = FileDevice::open_rw(&path).expect("open read-write");
        let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
        let (a, _) = fs.create_file(sb.rootino, b"a", 0o644).expect("create a");
        let (b, _) = fs.create_file(sb.rootino, b"b", 0o644).expect("create b");
        fs.unmount().expect("unmount");
        (a, b)
    };

    // Clear the align bit, so the chunk is looked up, and break the root of
    // the inode B+tree the lookup reads.
    {
        let dev = FileDevice::open_rw(&path).expect("open read-write");
        clear_align_bit(&dev, &sb);
        let (root, _) = inode_tree_root(&dev, &sb);
        dev.write_at(u64::from(root) * u64::from(sb.blocksize), &[0u8; 4])
            .expect("break the inode B+tree root's magic");
        dev.flush().expect("flush");
    }

    let dev = FileDevice::open_rw(&path).expect("open read-write");
    let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
    let before = image::Snapshot::of(&path);

    let err = fs
        .write_into_empty_file(empty, &[0xA5; 5000])
        .expect_err("an inode whose cluster cannot be found cannot be logged");
    before.assert_unchanged(&path, &format!("write_into_empty_file refused ({err})"));

    let err = fs
        .write(grown, 0, &[0x5A; 5000])
        .expect_err("an inode whose cluster cannot be found cannot be logged");
    before.assert_unchanged(&path, &format!("write refused ({err})"));
}

/// A create that makes a new inode chunk on a volume without the inode
/// alignment logs the new inode against the cluster Linux reads (#681).
///
/// Without the alignment Linux finds a chunk in the inode B+tree, inside the
/// transaction, so it sees the record the create is adding. The driver has to
/// see it too: the chunk is not on the device until the record is replayed.
#[test]
fn a_create_that_makes_a_chunk_on_an_unaligned_volume_logs_its_cluster() {
    let volume = scratch::Volume::empty(
        SUITE,
        &format!("{}-new-chunk.img", std::process::id()),
        300 * 1024 * 1024,
    );
    let path = volume.path().to_path_buf();
    let sb = {
        let dev = FileDevice::open_rw(&path).expect("open the image read-write");
        mkfs::format(&dev, &Options::default()).expect("format")
    };
    // 4 KiB blocks of eight 512-byte inodes, 16 KiB (4-block) clusters, and
    // no alignment once the bit is cleared: the chunk is looked up.
    assert_eq!(
        (sb.blocksize, sb.inodesize, sb.inode_cluster_bytes()),
        (4096, 512, 16384)
    );
    {
        let dev = FileDevice::open_rw(&path).expect("open read-write");
        let sector = usize::from(sb.sectsize);
        let mut primary = vec![0u8; sector];
        dev.read_at(0, &mut primary).expect("read the superblock");
        let versionnum =
            u16::from_be_bytes([primary[100], primary[101]]) & !version_flags::ALIGNBIT;
        primary[100..102].copy_from_slice(&versionnum.to_be_bytes());
        fs_xfs::super_write::stamp_crc(&mut primary);
        dev.write_at(0, &primary).expect("write the superblock");
        dev.flush().expect("flush");
    }

    let dev = FileDevice::open_rw(&path).expect("open read-write");
    let fs = Filesystem::mount_rw(Arc::new(dev)).expect("mount read-write");
    let first_chunk = sb.rootino >> 6;
    let (ino, lsn) = (0..)
        .find_map(|n| {
            let (ino, lsn) = fs
                .create_file(sb.rootino, format!("f{n}").as_bytes(), 0o644)
                .unwrap_or_else(|e| panic!("create f{n}: {e:?}"));
            (ino >> 6 != first_chunk).then_some((ino, lsn))
        })
        .expect("a create past the first chunk");
    let items = logged_items(&path, &sb, lsn);
    let &(_, blkno, len, boffset) = items
        .iter()
        .find(|item| item.0 == ino)
        .unwrap_or_else(|| panic!("no item for inode {ino} in {items:?}"));
    // The 62nd create fills the mkfs chunk (64 inodes, the root and the two
    // realtime inodes among them) and makes a chunk at the first free run of
    // 8 blocks, group block 24: inode 24 * 8 = 192, its first. Its cluster is
    // blocks 24..28, basic block 192, 32 basic blocks long, offset 0.
    assert_eq!(ino, 192, "where this test expects the new chunk");
    assert_eq!((blkno, len, boffset), (192, 32, 0));
    drop(fs);

    // The record replays: a mount reads the new inode from it.
    let fs = Filesystem::mount(Arc::new(FileDevice::open(&path).expect("open")))
        .expect("a volume holding the records mounts, replaying them");
    assert!(fs.was_replayed());
    let inode = fs.read_inode(ino).expect("the new inode, replayed");
    assert_eq!(
        inode.mode & 0o170000,
        0o100000,
        "inode {ino} replayed as {:o}",
        inode.mode
    );
}
