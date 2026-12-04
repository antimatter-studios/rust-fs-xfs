//! Which blocks of an allocation group hold the volume's own structures.
//!
//! Where the volume has a reverse map, it says who holds each block. Most
//! volumes this crate formats have none, and there nothing but the
//! structures themselves says that a free-space record or a file's extent
//! covers one of them. This answers that for a given range.
//!
//! What it reads is bounded: the group's headers, the interior nodes of its
//! trees (a pointer names a leaf without the leaf being read), and the part
//! of the inode tree that can hold a chunk in the range.

use crate::ag::{agf_btree, Agf, Agi};
use crate::alloc_btree::FreeExtent;
use crate::error::{Error, Result};
use crate::inode_btree::{InodeChunk, Which};
use crate::superblock::Superblock;
use std::collections::BTreeMap;

pub(crate) struct Structures<'a> {
    sb: &'a Superblock,
    device: &'a dyn fs_core::BlockRead,
    agno: u32,
    /// Runs that hold a structure: the group's headers, and the log.
    runs: Vec<(u64, u64, &'static str)>,
    /// Single blocks that hold one, each with what it holds.
    blocks: BTreeMap<u64, &'static str>,
    inode_tree: (u32, u32),
}

impl<'a> Structures<'a> {
    pub(crate) fn open(
        sb: &'a Superblock,
        device: &'a dyn fs_core::BlockRead,
        agno: u32,
    ) -> Result<Self> {
        let sector = u64::from(sb.sectsize);
        let ag_start = u64::from(agno) * u64::from(sb.agblocks) * u64::from(sb.blocksize);
        let header = |n: u64| -> Result<Vec<u8>> {
            let mut raw = vec![0u8; sector as usize];
            device.read_at(ag_start + n * sector, &mut raw)?;
            Ok(raw)
        };
        let agf = Agf::parse(&header(1)?, sb, agno)?;
        let agi = Agi::parse(&header(2)?, sb, agno)?;
        let agfl = crate::agfl::Agfl::parse(&header(3)?, sb, &agf, agno)?;

        // The block holding the group's last header sector, and those below.
        let headers = 3 * sector / u64::from(sb.blocksize) + 1;
        let mut runs = vec![(0, headers, "the group's headers")];
        let mut blocks: BTreeMap<u64, &'static str> = agfl
            .entries(sb)
            .into_iter()
            .map(|b| (u64::from(b), "the group's free list"))
            .collect();
        let (log_agno, log_start) = crate::group_write::split_fsblock(sb, sb.logstart);
        if sb.logstart != 0 && log_agno == agno {
            runs.push((u64::from(log_start), u64::from(sb.logblocks), "the log"));
        }
        let mut tree = |shape, root, levels, what| -> Result<()> {
            for block in crate::ag_btree::tree_blocks(sb, shape, agno, root, levels, |b| {
                read_block(sb, device, agno, b)
            })? {
                blocks.insert(u64::from(block), what);
            }
            Ok(())
        };
        use crate::alloc_btree::Order;
        for (order, n) in [
            (Order::ByBlock, agf_btree::BNO),
            (Order::ByCount, agf_btree::CNT),
        ] {
            tree(
                order.shape(),
                agf.roots[n],
                agf.levels[n],
                "a free-space tree",
            )?;
        }
        if sb.has_rmapbt() && agf.levels[agf_btree::RMAP] > 0 {
            let n = agf_btree::RMAP;
            tree(
                crate::rmap::shape(),
                agf.roots[n],
                agf.levels[n],
                "the reverse map",
            )?;
        }
        if sb.has_reflink() && agf.refcount_level > 0 {
            tree(
                crate::refcount::shape(),
                agf.refcount_root,
                agf.refcount_level,
                "the reference counts",
            )?;
        }
        let shape = |which| crate::inode_btree::shape(which, sb.is_v5());
        tree(shape(Which::All), agi.root, agi.level, "the inode tree")?;
        if sb.has_finobt() && agi.free_level > 0 {
            tree(
                shape(Which::WithFreeInodes),
                agi.free_root,
                agi.free_level,
                "the free-inode tree",
            )?;
        }
        Ok(Structures {
            sb,
            device,
            agno,
            runs,
            blocks,
            inode_tree: (agi.root, agi.level),
        })
    }

    /// `block` no longer holds a structure: the record being built gives it
    /// back.
    pub(crate) fn forget(&mut self, block: u32) {
        self.blocks.remove(&u64::from(block));
    }

    /// Refuse a range that covers a structure.
    ///
    /// # Errors
    ///
    /// [`Error::BadSuperblock`] naming the structure, and whatever reading
    /// the inode tree returns.
    pub(crate) fn check(&self, what: &str, range: FreeExtent) -> Result<()> {
        let (start, end) = (
            u64::from(range.startblock),
            u64::from(range.startblock) + u64::from(range.blockcount),
        );
        let clash = |at: u64, holds: &str| {
            Err(Error::BadSuperblock(format!(
                "AG {}: {what} group blocks {start}..{end}, and block {at} holds {holds}",
                self.agno
            )))
        };
        let run = self
            .runs
            .iter()
            .find(|&&(at, len, _)| at < end && start < at + len);
        if let Some(&(at, _, holds)) = run {
            return clash(at.max(start), holds);
        }
        if let Some((&at, holds)) = self.blocks.range(start..end).next() {
            return clash(at, holds);
        }
        let per_block = u64::from(self.sb.inopblock).max(1);
        let sparse = self.sb.has_sparse_inodes();
        let chunks = crate::ag_btree::walk_between(
            self.sb,
            crate::inode_btree::shape(Which::All, self.sb.is_v5()),
            self.agno,
            self.inode_tree.0,
            self.inode_tree.1,
            (
                (start * per_block).min(u64::from(u32::MAX)) as u32,
                (end * per_block - 1).min(u64::from(u32::MAX)) as u32,
            ),
            |b| read_block(self.sb, self.device, self.agno, b),
            |buf, at| crate::inode_btree::record(buf, at, sparse),
        )?;
        for chunk in chunks {
            let chunk: InodeChunk = chunk?;
            for n in (0..crate::inode_btree::INODES_PER_CHUNK).filter(|&n| chunk.exists(n)) {
                let at = (u64::from(chunk.startino) + u64::from(n)) / per_block;
                if (start..end).contains(&at) {
                    return clash(at, "inodes");
                }
            }
        }
        Ok(())
    }
}

fn read_block(
    sb: &Superblock,
    device: &dyn fs_core::BlockRead,
    agno: u32,
    agblock: u32,
) -> Result<Vec<u8>> {
    let mut raw = vec![0u8; sb.blocksize as usize];
    let at =
        (u64::from(agno) * u64::from(sb.agblocks) + u64::from(agblock)) * u64::from(sb.blocksize);
    device.read_at(at, &mut raw)?;
    Ok(raw)
}
