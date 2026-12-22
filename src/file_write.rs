//! Giving a file blocks it did not have, through the log.
//!
//! [`crate::write`] can overwrite bytes that already exist, because an
//! overwrite touches no metadata and so needs no journal. Everything
//! else a write might do — making a file longer, giving an empty one
//! contents at all — has to take blocks out of an allocation group and
//! say so in a record. This is that.
//!
//! It is the mirror of [`crate::truncate`], and shares its machinery
//! through [`crate::group_write`]: the same group header, the same two
//! free-space trees, the same buffer items. The difference is the
//! direction the records move, and one thing that has no counterpart in
//! truncating.
//!
//! # The file's contents are not in the record
//!
//! XFS journals metadata, not data. So this writes the file's bytes
//! **straight to their blocks** and logs only the change to the free
//! space and the inode. That is not a shortcut — it is what XFS does,
//! and it is why a torn write leaves a file holding a mixture of old and
//! new bytes rather than a filesystem that has to be repaired.
//!
//! It does mean the ordering matters. The data goes down first and the
//! record last, so a machine that dies between them leaves blocks that
//! were written but never claimed: lost space until the next repair,
//! rather than a file pointing at blocks holding something else.
//!
//! ```text
//! op  what
//!  0   START
//!  1   transaction header
//!  2   the group header's buffer item, and its dirty chunk
//!  ..  the by-block tree's root, and its dirty chunks
//!  ..  the by-length tree's root, and its dirty chunks
//!  ..  the inode's format, core and extent list
//!  ..  COMMIT
//! ```
//!
//! Twelve operations for the smallest case — one more than a truncate,
//! because the inode logs its extent list as well as its core.
//!
//! # Which blocks it takes
//!
//! The first free run long enough to hold the file, in the allocation
//! group the inode itself lives in.
//!
//! That policy is this driver's, not XFS's — XFS weighs locality,
//! contiguity and several other things, and none of that is visible in a
//! record. Any run that is genuinely free produces a filesystem the
//! kernel accepts; the choice only affects how well laid out it is.
//! Saying so plainly is better than implying a fidelity that is not
//! there.
//!
//! # What it will not do
//!
//! Each is refused by name rather than attempted:
//!
//! - a v4 filesystem;
//! - a file that already has extents, since appending to one means
//!   merging with or following the extents it has;
//! - a write of no bytes, or of more than one extent can hold;
//! - no single free run long enough in the inode's own group, which needs
//!   more than one extent or another group's space;
//! - an inode the volume keeps for itself;
//! - a real-time file.
//!
//! The group's trees are edited at whatever depth they are.

use crate::error::{Error, Result};
use crate::extent::{Extent, BLOCKCOUNT_MAX};
use crate::fs::Filesystem;
use crate::inode::Format;
use crate::log_write::{
    inode_log_format_with_fork, log_dinode_from_disk, trans_header, Op, XFS_ILOG_CORE,
    XFS_TRANS_CHECKPOINT, XLOG_COMMIT_TRANS, XLOG_START_TRANS,
};

use crate::format::log_items::inode_log_format::XFS_ILOG_DEXT;

/// An operation's payload is padded to four bytes; the fork's own length
/// is not.
const OP_ALIGN: usize = 4;

/// Offsets within the on-disk inode core that gaining blocks changes.
mod inode {
    pub const SIZE: usize = 56;
    pub const NBLOCKS: usize = 64;
    pub const NEXTENTS: usize = 76;
    pub const NEXTENTS64: usize = 24;
    pub const CHANGECOUNT: usize = 104;
    pub const FLAGS2: usize = 120;
}

/// The inode core of a file that now holds `blocks` blocks and `size`
/// bytes in one extent.
fn filled_core(raw: &[u8], size: u64, blocks: u64) -> Vec<u8> {
    let mut core = raw.to_vec();
    core[inode::SIZE..inode::SIZE + 8].copy_from_slice(&size.to_be_bytes());
    core[inode::NBLOCKS..inode::NBLOCKS + 8].copy_from_slice(&blocks.to_be_bytes());

    // Where the data-extent count lives depends on a feature bit in the
    // inode itself rather than in the superblock, because it is the
    // inode's own encoding that matters.
    let nrext64 = u64::from_be_bytes(
        raw[inode::FLAGS2..inode::FLAGS2 + 8]
            .try_into()
            .expect("8 bytes"),
    ) & crate::format::log_items::log_dinode::flags2::DI_FLAGS2_NREXT64
        != 0;
    if nrext64 {
        core[inode::NEXTENTS64..inode::NEXTENTS64 + 8].copy_from_slice(&1u64.to_be_bytes());
    } else {
        core[inode::NEXTENTS..inode::NEXTENTS + 4].copy_from_slice(&1u32.to_be_bytes());
    }

    let at = inode::CHANGECOUNT;
    let now = u64::from_be_bytes(core[at..at + 8].try_into().expect("8 bytes"));
    core[at..at + 8].copy_from_slice(&now.wrapping_add(1).to_be_bytes());
    core
}

impl Filesystem {
    /// Return the block count for a single-extent write of `size` bytes.
    ///
    /// An unencodable length is refused before the caller creates a file
    /// or allocates its data blocks. Free space is checked when writing.
    pub fn single_extent_write_blocks(&self, size: u64) -> Result<u32> {
        let blocks = size.div_ceil(u64::from(self.sb.blocksize));
        if blocks > BLOCKCOUNT_MAX {
            return Err(Error::UnsupportedFeature(format!(
                "{size} bytes needs {blocks} blocks, more than one extent can hold"
            )));
        }
        Ok(blocks as u32)
    }

    /// Give an empty file `data` as its contents, writing the blocks and
    /// logging the change.
    ///
    /// The bytes go to their blocks directly and only the metadata is
    /// logged, which is what XFS does. Returns the sequence number the
    /// record was given.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] unless opened with [`Filesystem::mount_rw`],
    /// [`Error::NotAFile`] for anything but a regular file, and
    /// [`Error::UnsupportedFeature`] for each of the shapes listed in
    /// this module's documentation.
    pub fn write_into_empty_file(&self, ino: u64, data: &[u8]) -> Result<u64> {
        self.write_into_empty_file_from(ino, data.len() as u64, data)
    }

    /// Whether [`Filesystem::write_into_empty_file_from`] would be refused
    /// for `size` bytes. Nothing is written: the fill is planned whole, its
    /// record included, and stops where it would first read its source.
    ///
    /// # Errors
    ///
    /// The refusal the fill would give.
    pub fn check_write_into_empty_file(&self, ino: u64, size: u64) -> Result<()> {
        struct Unread<'a>(&'a std::cell::Cell<bool>);
        impl std::io::Read for Unread<'_> {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                self.0.set(true);
                Err(std::io::Error::other("the source of a trial is not read"))
            }
        }
        let reached = std::cell::Cell::new(false);
        match self.write_into_empty_file_from(ino, size, Unread(&reached)) {
            Err(_) if reached.get() => Ok(()),
            Err(refused) => Err(refused),
            Ok(_) => Err(Error::Internal(format!(
                "a trial fill of {size} bytes read nothing"
            ))),
        }
    }

    /// Fill an empty file with exactly `size` bytes from a reader, using
    /// bounded payload memory. The inode and allocation changes are logged
    /// only after the data is written and flushed. A source read error leaves
    /// the file empty and the blocks free.
    pub fn write_into_empty_file_from(
        &self,
        ino: u64,
        size: u64,
        mut source: impl std::io::Read,
    ) -> Result<u64> {
        let device = self.writable_device()?;
        if !self.sb.is_v5() {
            return Err(Error::UnsupportedFeature(
                "writing allocates v5 metadata; a v4 filesystem is not supported".into(),
            ));
        }
        if size == 0 {
            return Err(Error::UnsupportedFeature(
                "a write of no bytes allocates nothing and has nothing to log".into(),
            ));
        }

        self.refuse_internal_inode(ino)?;
        let (file, raw) = self.read_inode_raw(ino)?;
        if !file.is_regular_file() {
            return Err(Error::NotAFile);
        }
        if file.is_realtime() {
            return Err(Error::UnsupportedFeature(format!(
                "inode {ino} keeps its data on the real-time device, which has no \
                 allocation groups to take blocks from"
            )));
        }
        if file.format != Format::Extents || file.nextents != 0 || file.size != 0 {
            return Err(Error::UnsupportedFeature(format!(
                "inode {ino} already holds {} bytes in {} extents; appending means merging \
                 with or following the extents it has, which is not implemented",
                file.size, file.nextents
            )));
        }

        let blocksize = u64::from(self.sb.blocksize);
        let want = self.single_extent_write_blocks(size)?;
        let blocks = u64::from(want);

        // The inode's own group, for locality. Any group would produce a
        // filesystem the kernel accepts; this one keeps the file near
        // the inode that names it.
        let (agno, _, _) = self.sb.split_ino(ino);
        if agno >= self.sb.agcount {
            return Err(Error::BadSuperblock(format!(
                "inode {ino} names allocation group {agno}, but there are only {}",
                self.sb.agcount
            )));
        }
        let ag_start = u64::from(agno) * u64::from(self.sb.agblocks) * blocksize;

        // ONE EDITOR FOR THE GROUP, at whatever depth its trees are.
        // This read the group's header and trees itself and refused any
        // of them deeper than one block; `GroupAlloc` reads them with
        // the walker and lays them out again.
        let mut group = crate::group_write::GroupAlloc::open(&self.sb, self.device(), agno)?;
        let agblock = group.take(want, ino as i64, 0)?;
        let group_items = group.into_items()?;
        let quota_blocks = i64::try_from(blocks)
            .map_err(|_| Error::UnsupportedFeature("quota block delta overflowed".into()))?;
        let quota_items = crate::quota::accounting_items(
            self,
            &[crate::quota::QuotaChange {
                uid: file.uid,
                gid: file.gid,
                project_id: crate::quota::project_id(&raw),
                blocks_fs: quota_blocks,
                inodes: 0,
            }],
        )?;

        // The logged core and the inode's cluster, both of which can refuse,
        // before the file's data goes down.
        let core = filled_core(&raw, size, blocks);
        let logged = log_dinode_from_disk(&core)
            .map_err(|why| Error::UnsupportedFeature(format!("inode {ino}: {why}")))?;
        let buffer = self.inode_buffer(ino)?;

        // The extent record names a filesystem block, which packs the
        // group and the block within it.
        let fsblock = (u64::from(agno) << self.sb.agblklog) | u64::from(agblock);
        let extent = Extent {
            startoff: 0,
            startblock: fsblock,
            blockcount: blocks,
            unwritten: false,
        };
        let fork = extent.to_bytes()?.to_vec();
        let dsize = fork.len();
        let mut fork_op = fork;
        fork_op.resize(dsize.div_ceil(OP_ALIGN) * OP_ALIGN, 0);

        // Three operations for the inode this time — format, core and
        // extent list — where a truncate logs two.
        let item_ops = group_items.iter().map(|i| i.op_count()).sum::<usize>()
            + quota_items.iter().map(|i| i.op_count()).sum::<usize>()
            + 3;

        // Kept for the overlay, which needs the same bytes the record
        // carries (#89).
        let logged_fork = fork_op[..dsize].to_vec();
        let write_data = || -> Result<()> {
            // The file's own bytes, straight to their blocks, before the
            // record that claims them. A machine that dies between the two
            // leaves blocks written but unclaimed — lost space, not a file
            // pointing at someone else's data.
            let mut at = ag_start + u64::from(agblock) * blocksize;
            // An integral number of blocks, so only the last write needs padding.
            let capacity = (64 * 1024 / blocksize).max(1) * blocksize;
            let mut buf = vec![0; capacity.min(blocks * blocksize) as usize];
            let mut left = size;
            while left != 0 {
                let n = left.min(buf.len() as u64) as usize;
                source
                    .read_exact(&mut buf[..n])
                    .map_err(|e| Error::Io(format!("read write source: {e}")))?;
                let padded = (n as u64).div_ceil(blocksize) * blocksize;
                buf[n..padded as usize].fill(0);
                device.write_at(at, &buf[..padded as usize])?;
                at += padded;
                left -= n as u64;
            }
            device.flush()?;
            Ok(())
        };
        let lsn = self.commit_record_after(write_data, |tid| {
            let mut ops = vec![
                Op {
                    flags: XLOG_START_TRANS,
                    data: Vec::new(),
                },
                Op {
                    flags: 0,
                    data: trans_header(tid, XFS_TRANS_CHECKPOINT, item_ops as u32),
                },
            ];
            for item in &group_items {
                ops.extend(item.ops());
            }
            for item in &quota_items {
                ops.extend(item.ops());
            }
            ops.push(Op {
                flags: 0,
                data: inode_log_format_with_fork(
                    ino,
                    XFS_ILOG_CORE | XFS_ILOG_DEXT,
                    &buffer,
                    dsize as u16,
                ),
            });
            ops.push(Op {
                flags: 0,
                data: logged,
            });
            ops.push(Op {
                flags: 0,
                data: fork_op,
            });
            ops.push(Op {
                flags: XLOG_COMMIT_TRANS,
                data: Vec::new(),
            });
            ops
        })?;

        // What the record says is now what this mount reads (#89).
        self.logged_buffers(&group_items);
        for item in &quota_items {
            item.apply_overlay(self)?;
        }
        self.logged_inode(ino, &core, &logged_fork)?;

        Ok(lsn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file that has just been given blocks says so in three places,
    /// and each of them is read by something different: the size by
    /// anything reading the file, the block count by quota and repair,
    /// the extent count by the fork parser.
    #[test]
    fn a_filled_core_records_the_size_the_blocks_and_the_extent() {
        let mut raw = vec![0u8; 176];
        // A v3 inode with neither bigtime nor nrext64.
        raw[inode::FLAGS2..inode::FLAGS2 + 8].copy_from_slice(&0u64.to_be_bytes());

        let core = filled_core(&raw, 1000, 1);
        assert_eq!(
            u64::from_be_bytes(core[inode::SIZE..inode::SIZE + 8].try_into().unwrap()),
            1000
        );
        assert_eq!(
            u64::from_be_bytes(core[inode::NBLOCKS..inode::NBLOCKS + 8].try_into().unwrap()),
            1
        );
        assert_eq!(
            u32::from_be_bytes(
                core[inode::NEXTENTS..inode::NEXTENTS + 4]
                    .try_into()
                    .unwrap()
            ),
            1
        );
    }

    /// Under `nrext64` the data-extent count is a 64-bit field somewhere
    /// else entirely, and writing the old one would leave the inode
    /// claiming no extents while holding one.
    #[test]
    fn the_extent_count_follows_the_inodes_own_feature_bit() {
        use crate::format::log_items::log_dinode::flags2::DI_FLAGS2_NREXT64;

        let mut raw = vec![0u8; 176];
        raw[inode::FLAGS2..inode::FLAGS2 + 8].copy_from_slice(&DI_FLAGS2_NREXT64.to_be_bytes());

        let core = filled_core(&raw, 1000, 1);
        assert_eq!(
            u64::from_be_bytes(
                core[inode::NEXTENTS64..inode::NEXTENTS64 + 8]
                    .try_into()
                    .unwrap()
            ),
            1
        );
        assert_eq!(
            u32::from_be_bytes(
                core[inode::NEXTENTS..inode::NEXTENTS + 4]
                    .try_into()
                    .unwrap()
            ),
            0,
            "the 32-bit count must be left alone under nrext64"
        );
    }

    /// The change counter is what says the inode has moved on.
    #[test]
    fn the_change_counter_advances() {
        let mut raw = vec![0u8; 176];
        raw[inode::CHANGECOUNT..inode::CHANGECOUNT + 8].copy_from_slice(&41u64.to_be_bytes());
        let core = filled_core(&raw, 1, 1);
        assert_eq!(
            u64::from_be_bytes(
                core[inode::CHANGECOUNT..inode::CHANGECOUNT + 8]
                    .try_into()
                    .unwrap()
            ),
            42
        );
    }
}
