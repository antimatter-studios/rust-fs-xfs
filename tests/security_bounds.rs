//! Untrusted superblock geometry must not choose an allocation size.
//!
//! A tiny device whose superblock claims an enormous data section let
//! `Filesystem::read_file` size its buffer from `sb_dblocks` instead of
//! from the bytes the device can actually hold, so an extents inode with
//! a large `di_size` aborted the process or returned a buffer far larger
//! than the image.

use fs_core::BlockRead;
use fs_xfs::inode::{Format, Inode, Timestamp};
use fs_xfs::Filesystem;
use std::sync::Arc;

struct TinyDev(Vec<u8>);

impl BlockRead for TinyDev {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        let start = usize::try_from(offset).map_err(|_| fs_core::Error::OutOfBounds {
            offset,
            len: buf.len() as u64,
            size: self.0.len() as u64,
        })?;
        let end = start
            .checked_add(buf.len())
            .ok_or(fs_core::Error::OutOfBounds {
                offset,
                len: buf.len() as u64,
                size: self.0.len() as u64,
            })?;
        if end > self.0.len() {
            return Err(fs_core::Error::OutOfBounds {
                offset,
                len: buf.len() as u64,
                size: self.0.len() as u64,
            });
        }
        buf.copy_from_slice(&self.0[start..end]);
        Ok(())
    }

    fn size_bytes(&self) -> u64 {
        self.0.len() as u64
    }
}

/// A syntactically valid v4 superblock on a 1 MiB device claiming a
/// 4 TiB data section, with an empty internal log and an empty AGI.
fn tiny_device_claiming_a_huge_filesystem() -> Arc<TinyDev> {
    let len = 1 << 20;
    let mut bytes = vec![0u8; len];
    let sb = &mut bytes[..512];
    sb[0..4].copy_from_slice(&fs_xfs::superblock::XFS_SB_MAGIC.to_be_bytes());
    sb[4..8].copy_from_slice(&4096u32.to_be_bytes()); // blocksize
    sb[8..16].copy_from_slice(&(1u64 << 30).to_be_bytes()); // dblocks: 4 TiB
    sb[48..56].copy_from_slice(&2u64.to_be_bytes()); // logstart (AG 0, block 2)
    sb[56..64].copy_from_slice(&128u64.to_be_bytes()); // rootino
    sb[84..88].copy_from_slice(&(1u32 << 30).to_be_bytes()); // agblocks
    sb[88..92].copy_from_slice(&1u32.to_be_bytes()); // agcount
    sb[96..100].copy_from_slice(&16u32.to_be_bytes()); // logblocks
    sb[100..102].copy_from_slice(&4u16.to_be_bytes()); // versionnum: v4
    sb[102..104].copy_from_slice(&512u16.to_be_bytes()); // sectsize
    sb[104..106].copy_from_slice(&512u16.to_be_bytes()); // inodesize
    sb[106..108].copy_from_slice(&8u16.to_be_bytes()); // inopblock
    sb[120] = 12; // blocklog
    sb[121] = 9; // sectlog
    sb[122] = 9; // inodelog
    sb[123] = 3; // inopblog
    sb[124] = 30; // agblklog
                  // The unmounted-unlinked check reads the AGI in sector 2 of the AG.
    let agi = 2 * 512;
    bytes[agi..agi + 4].copy_from_slice(&fs_xfs::ag::XFS_AGI_MAGIC.to_be_bytes());
    bytes[agi + 12..agi + 16].copy_from_slice(&(1u32 << 30).to_be_bytes()); // length
    bytes[agi + 24..agi + 28].copy_from_slice(&1u32.to_be_bytes()); // level
    for slot in 0..64 {
        let at = agi + 40 + slot * 4;
        bytes[at..at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    }
    Arc::new(TinyDev(bytes))
}

#[test]
fn read_file_is_bounded_by_the_device_not_the_claimed_superblock() {
    let device = tiny_device_claiming_a_huge_filesystem();
    let fs = Filesystem::mount(device).expect("the synthetic superblock mounts");
    let inode = Inode {
        ino: 128,
        mode: 0o100_644,
        version: 2,
        format: Format::Extents,
        aformat: Format::Dev,
        uid: 0,
        gid: 0,
        nlink: 1,
        size: 16 << 20,
        nblocks: 0,
        nextents: 0,
        anextents: 0,
        forkoff: 0,
        flags: 0,
        flags2: 0,
        gen: 0,
        next_unlinked: u32::MAX,
        atime: Timestamp { sec: 0, nsec: 0 },
        mtime: Timestamp { sec: 0, nsec: 0 },
        ctime: Timestamp { sec: 0, nsec: 0 },
        crtime: Timestamp { sec: 0, nsec: 0 },
    };
    let raw = vec![0u8; 512];
    let read = fs.read_file(&inode, &raw);
    assert!(
        matches!(
            read,
            Err(fs_xfs::Error::BadSuperblock(_)) | Err(fs_xfs::Error::UnsupportedFeature(_))
        ),
        "a 16 MiB inode on a 1 MiB device was read whole: {:?}",
        read.map(|bytes| bytes.len())
    );
}
