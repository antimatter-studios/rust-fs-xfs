//! The reverse-mapping B+tree: which extent belongs to whom.
//!
//! `rmapbt` records, for every extent in an allocation group, what owns
//! it. The kernel keeps one record per contiguous run, so the tree
//! answers "who has block N" without walking every inode — which is what
//! `xfs_repair` and the online scrubber use to check everything else.
//!
//! # Why a driver that writes has to care
//!
//! Every allocation adds a record and every free removes one. A driver
//! that allocates without adding leaves a block owned by nobody; one
//! that frees without removing leaves a record pointing at free space.
//! Neither fails at the time. `xfs_repair` is what notices:
//!
//! ```text
//! Missing reverse-mapping record for (0/13) len 1 owner 131 off 0
//! ```
//!
//! This driver refused a read-write mount of such a filesystem rather
//! than write one wrong. `mkfs.xfs` turns the feature on by default,
//! though, so refusing meant refusing an ordinary volume.
//!
//! # The record, as the kernel writes it
//!
//! Measured on a filesystem the kernel populated, read back with
//! `xfs_db`. A one-block file at group block 12 owned by inode 131:
//!
//! ```text
//! recs[5] = [startblock,blockcount,owner,offset,extentflag,attrfork,bmbtblock]
//!           [12,1,131,0,0,0,0]
//! ```
//!
//! Owners below zero are the reserved ones — `-3` the filesystem's own
//! headers, `-5` the free-space trees, `-6` the inode tree, `-7` the
//! inode chunks — so the field is signed.
//!
//! The three flags live in the top bits of `rm_offset` rather than in a
//! field of their own, which is why this keeps the offset raw.

use crate::error::{Error, Result};
use crate::group_write::btree;

/// `sizeof(struct xfs_rmap_rec)`.
pub const RECORD: usize = 24;

/// The reserved owners, which are negative so they cannot be mistaken
/// for an inode number.
///
/// Read off a filesystem the kernel populated: `-3` beside the group's
/// own headers, `-5` beside the free-space trees, `-6` beside the inode
/// tree, `-7` beside the inode chunks.
pub const OWN_FS: i64 = -3;
/// `XFS_RMAP_OWN_LOG` — an internal log.
pub const OWN_LOG: i64 = -4;
/// `XFS_RMAP_OWN_AG` — the free-space trees and the free list.
pub const OWN_AG: i64 = -5;
/// `XFS_RMAP_OWN_INOBT` — the inode B+trees.
pub const OWN_INOBT: i64 = -6;
/// `XFS_RMAP_OWN_INODES` — the blocks that hold inode chunks.
pub const OWN_INODES: i64 = -7;
/// `XFS_RMAP_OWN_REFC` — the reference-count B+tree.
pub const OWN_REFC: i64 = -8;
/// `XFS_RMAP_OWN_COW` — copy-on-write staging extents.
pub const OWN_COW: i64 = -9;

/// `XFS_RMAP_OFF_ATTR_FORK` — the extent belongs to the attribute fork.
pub const OFF_ATTR_FORK: u64 = 1 << 63;
/// `XFS_RMAP_OFF_BMBT_BLOCK` — a block of the inode's own map, not data.
pub const OFF_BMBT_BLOCK: u64 = 1 << 62;
/// `XFS_RMAP_OFF_UNWRITTEN` — allocated but never written.
pub const OFF_UNWRITTEN: u64 = 1 << 61;
/// What is left of `rm_offset` once the flags are taken out.
pub const OFF_MASK: u64 = (1 << 54) - 1;

/// One record: an extent, and what owns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rmap {
    /// Group-relative, like every other record in an AG tree.
    pub startblock: u32,
    pub blockcount: u32,
    /// An inode number, or one of the reserved negative owners.
    pub owner: i64,
    /// `rm_offset` whole, flags included. Kept raw because the flags
    /// have no field of their own and splitting them here would mean
    /// putting them back together on the way out.
    pub offset: u64,
}

impl Rmap {
    /// The file offset alone.
    pub fn file_offset(&self) -> u64 {
        self.offset & OFF_MASK
    }

    /// The flags alone.
    pub fn flags(&self) -> u64 {
        self.offset & !OFF_MASK
    }

    /// Whether this record is one of the reserved owners rather than an
    /// inode.
    ///
    /// It decides what "continues" means. A file's extents carry the
    /// offset within the file, so two records only join when the second
    /// starts where the first left off. The reserved owners have no such
    /// thing — the filesystem's headers are not at an offset within
    /// anything — and their offset is always zero, so adjacency on disk
    /// is the whole test.
    ///
    /// Getting that wrong is how a merge went undetected: two inode
    /// chunks at blocks 16 and 24, both owned by -7, both at offset
    /// zero. `0 + 8 == 0` is false, so they looked unrelated, and
    /// xfs_repair said otherwise -- `record 8 in block (0/5) of rmap
    /// tree should be merged with previous record`.
    fn is_reserved_owner(&self) -> bool {
        self.owner < 0
    }

    /// Whether `other` continues this record exactly: the same owner and
    /// flags, starting at the block after this one ends, and — for a
    /// file — at the file offset after this one ends.
    fn continues_into(&self, other: &Rmap) -> bool {
        if self.owner != other.owner || self.flags() != other.flags() {
            return false;
        }
        if self.startblock.checked_add(self.blockcount) != Some(other.startblock) {
            return false;
        }
        self.is_reserved_owner()
            || self.file_offset() + u64::from(self.blockcount) == other.file_offset()
    }
}

/// `RMB3` — the reverse-mapping tree. A v5 feature, so there is no v4
/// magic to pair it with.
pub const XFS_RMAP_CRC_MAGIC: u32 = 0x524d_4233;

/// A key is the record's start block, owner and offset -- the three
/// fields the tree is ordered by. Twenty bytes, where a record is
/// twenty-four.
const KEY: usize = 20;

/// What tells this tree from the group's other three.
pub fn shape() -> crate::ag_btree::Shape {
    crate::ag_btree::Shape {
        name: "rmapbt",
        magic_v4: None,
        magic_v5: XFS_RMAP_CRC_MAGIC,
        record_len: RECORD,
        key_len: KEY,
        // AN INTERVAL TREE. A node entry carries the lowest key below
        // it and the highest, so a search for an overlapping range can
        // tell whether it need descend at all -- and so a node holds
        // fewer entries than its key width alone suggests.
        overlapping: true,
    }
}

/// One record, decoded from `at` bytes into `buf`.
pub fn decode(buf: &[u8], at: usize) -> Rmap {
    Rmap {
        startblock: u32::from_be_bytes(buf[at..at + 4].try_into().expect("4 bytes")),
        blockcount: u32::from_be_bytes(buf[at + 4..at + 8].try_into().expect("4 bytes")),
        owner: i64::from_be_bytes(buf[at + 8..at + 16].try_into().expect("8 bytes")),
        offset: u64::from_be_bytes(buf[at + 16..at + 24].try_into().expect("8 bytes")),
    }
}

/// One record written at `at` bytes into `buf`.
pub fn encode(buf: &mut [u8], at: usize, record: &Rmap) {
    buf[at..at + 4].copy_from_slice(&record.startblock.to_be_bytes());
    buf[at + 4..at + 8].copy_from_slice(&record.blockcount.to_be_bytes());
    buf[at + 8..at + 16].copy_from_slice(&record.owner.to_be_bytes());
    buf[at + 16..at + 24].copy_from_slice(&record.offset.to_be_bytes());
}

/// The key that stands for a record in a node: the three fields the
/// tree is ordered by, and not the whole record.
///
/// Twenty bytes where a record is twenty-four: the block count is not
/// part of the ordering, so it is not part of the key.
pub fn encode_key(buf: &mut [u8], at: usize, record: &Rmap) {
    buf[at..at + 4].copy_from_slice(&record.startblock.to_be_bytes());
    buf[at + 4..at + 12].copy_from_slice(&record.owner.to_be_bytes());
    buf[at + 12..at + 20].copy_from_slice(&record.offset.to_be_bytes());
}

/// The keys a node entry holds for the subtree beneath it: the lowest,
/// then the highest.
///
/// THE HIGH KEY IS THE MAXIMUM OVER THE WHOLE SUBTREE, not the key of
/// its last record. This is an interval tree because an extent can be
/// owned twice -- that is what a reflink filesystem is -- so a record
/// early in the subtree can reach past every record after it, and a
/// search that trusted the last record's end would miss it.
///
/// Measured against a kernel-written node: its first entry reads
/// `[0,-3,0,0,0]` low and `[388,95,0,0,0]` high, over a leaf whose
/// first record is `[0,2,-3,0]` -- so the low key is the first record's
/// key, and the high key is a record's END, `startblock + blockcount -
/// 1`, taken from whichever record reaches furthest.
///
/// Each record's end is computed as `xfs_rmapbt_init_high_key_from_rec`
/// does, and the maximum is taken as `xfs_rmapbt_diff_two_keys` orders
/// keys (#113). See [`high_key`].
pub fn write_keys(buf: &mut [u8], at: usize, records: &[Rmap]) {
    let Some(first) = records.first() else {
        return;
    };
    encode_key(buf, at, first);

    let high = records
        .iter()
        .map(high_key)
        .max_by_key(|k| (k.startblock, k.owner as u64, k.offset & OFF_MASK))
        .expect("at least one record");
    encode_key(buf, at + KEY, &high);
}

/// The high key one record contributes: where it ends, as the kernel's
/// `xfs_rmapbt_init_high_key_from_rec` computes it. Returned as an [`Rmap`]
/// whose `blockcount` is unused.
///
/// Three things the plain `start + count - 1` on every field got wrong:
///
/// - the OFFSET advances only for a record a file owns through its data
///   or attribute fork. A reserved owner (`OWN_FS`, `OWN_AG`, ...) or a
///   block of an inode's own map keeps its offset as it is -- these fill
///   every group's tree, and advancing their zero offset let one win a
///   comparison the kernel's key would have lost;
/// - the adjustment is added to the offset FIELD and the flags put back,
///   so a carry cannot land in `OFF_ATTR_FORK`, `OFF_BMBT_BLOCK` or
///   `OFF_UNWRITTEN`;
/// - a zero-length record, which only a malformed tree carries, ends
///   where it starts rather than underflowing -- a panic with overflow
///   checks on, and a wrapped high key without them.
///
/// And the maximum is taken in the kernel's key order, which compares
/// the owner UNSIGNED and the offset without its flags: a reserved owner
/// is negative here and sorts above every inode there.
pub fn high_key(r: &Rmap) -> Rmap {
    let adjust = r.blockcount.saturating_sub(1);
    let offset = if r.is_reserved_owner() || r.offset & OFF_BMBT_BLOCK != 0 {
        r.offset
    } else {
        ((r.offset & OFF_MASK) + u64::from(adjust)) | r.flags()
    };
    Rmap {
        startblock: r.startblock.saturating_add(adjust),
        blockcount: 0,
        owner: r.owner,
        offset,
    }
}

/// Every reverse-mapping record in a group, however deep its tree.
pub fn walk<F>(
    sb: &crate::superblock::Superblock,
    agno: u32,
    root: u32,
    levels: u32,
    read_agblock: F,
) -> Result<Vec<Rmap>>
where
    F: FnMut(u32) -> Result<Vec<u8>>,
{
    crate::ag_btree::walk(sb, shape(), agno, root, levels, read_agblock, decode)
}

/// The records of a single-level tree, read straight out of its root.
pub fn leaf_records(buf: &[u8], numrecs: u16) -> Vec<Rmap> {
    // A backstop: the count comes from `group_write::leaf_numrecs`,
    // which has already checked it against the block.
    let fit = buf.len().saturating_sub(btree::V5_BODY) / RECORD;
    (0..usize::from(numrecs).min(fit))
        .map(|i| {
            let at = btree::V5_BODY + i * RECORD;
            Rmap {
                startblock: u32::from_be_bytes(buf[at..at + 4].try_into().expect("4 bytes")),
                blockcount: u32::from_be_bytes(buf[at + 4..at + 8].try_into().expect("4 bytes")),
                owner: i64::from_be_bytes(buf[at + 8..at + 16].try_into().expect("8 bytes")),
                offset: u64::from_be_bytes(buf[at + 16..at + 24].try_into().expect("8 bytes")),
            }
        })
        .collect()
}

/// A tree root rewritten to hold `records`, with its count brought up to
/// date.
///
/// Records past the new count are left as they are rather than cleared,
/// for the reason `group_write::rebuild_leaf` gives: they are
/// unreachable, and leaving them alone keeps the change to the bytes
/// that actually changed.
pub fn rebuild_leaf(original: &[u8], records: &[Rmap]) -> Vec<u8> {
    let mut out = original.to_vec();
    out[btree::NUMRECS..btree::NUMRECS + 2].copy_from_slice(&(records.len() as u16).to_be_bytes());
    for (i, r) in records.iter().enumerate() {
        let at = btree::V5_BODY + i * RECORD;
        out[at..at + 4].copy_from_slice(&r.startblock.to_be_bytes());
        out[at + 4..at + 8].copy_from_slice(&r.blockcount.to_be_bytes());
        out[at + 8..at + 16].copy_from_slice(&r.owner.to_be_bytes());
        out[at + 16..at + 24].copy_from_slice(&r.offset.to_be_bytes());
    }
    // The checksum is deliberately left stale; recovery recomputes it.
    // See `group_write::restamp_crc`.
    out
}

/// How many records a v5 tree root of this block size can hold.
pub fn capacity(blocksize: u32) -> usize {
    (blocksize as usize - btree::V5_BODY) / RECORD
}

/// Add the record for a newly allocated extent.
///
/// Records are ordered by start block, and the tree holds no two records
/// for the same one, so the position is decided by the extent itself.
///
/// # Merging
///
/// The kernel keeps ONE record per contiguous run, so an extent that
/// continues its neighbour extends that record rather than adding
/// another beside it. Measured: growing a file from one block to four
/// turned `[12,1,131,0]` into `[12,4,131,0]`.
///
/// This refused that case until an inode chunk produced it. A chunk's
/// blocks land next to the chunk before them and carry the same reserved
/// owner, so allocating one on a filesystem with a reverse map is a
/// merge every time — and `xfs_repair` says so:
///
/// ```text
/// record 8 in block (0/5) of rmap tree should be merged with previous record
/// ```
///
/// Both neighbours are considered, and both can join at once: an extent
/// that exactly fills a gap between two records of the same owner
/// collapses all three into one.
pub fn insert(records: &mut Vec<Rmap>, rec: Rmap) -> Result<()> {
    let at = records
        .iter()
        .position(|r| r.startblock > rec.startblock)
        .unwrap_or(records.len());

    if let Some(before) = at.checked_sub(1).and_then(|i| records.get(i)) {
        let end = u64::from(before.startblock) + u64::from(before.blockcount);
        if end > u64::from(rec.startblock) {
            return Err(Error::UnsupportedFeature(format!(
                "an extent at group block {} overlaps the reverse-mapping record for \
                 {}..{} owned by {}",
                rec.startblock, before.startblock, end, before.owner
            )));
        }
    }

    let joins_before = at
        .checked_sub(1)
        .and_then(|i| records.get(i))
        .is_some_and(|before| before.continues_into(&rec));
    let joins_after = records
        .get(at)
        .is_some_and(|after| rec.continues_into(after));

    match (joins_before, joins_after) {
        // Fills the gap exactly: three records become one.
        (true, true) => {
            let after = records.remove(at);
            let before = &mut records[at - 1];
            before.blockcount = before
                .blockcount
                .checked_add(rec.blockcount)
                .and_then(|n| n.checked_add(after.blockcount))
                .ok_or_else(|| {
                    Error::UnsupportedFeature(
                        "merging three reverse-mapping records would overflow the block count"
                            .into(),
                    )
                })?;
        }
        // Extends the record before it.
        (true, false) => {
            let before = &mut records[at - 1];
            before.blockcount = before
                .blockcount
                .checked_add(rec.blockcount)
                .ok_or_else(|| {
                    Error::UnsupportedFeature(
                        "merging reverse-mapping records would overflow the block count".into(),
                    )
                })?;
        }
        // Extends the record after it, which now starts earlier.
        (false, true) => {
            let after = &mut records[at];
            after.blockcount = after
                .blockcount
                .checked_add(rec.blockcount)
                .ok_or_else(|| {
                    Error::UnsupportedFeature(
                        "merging reverse-mapping records would overflow the block count".into(),
                    )
                })?;
            after.startblock = rec.startblock;
            after.offset = rec.offset;
        }
        (false, false) => records.insert(at, rec),
    }
    Ok(())
}

/// Refuse blocks about to leave free space that a record already claims.
///
/// [`insert`] looks at the record before the new one. A record that starts
/// inside the new run is as much an owner: free space and the reverse map
/// disagree, and the run would be handed out over that owner's blocks.
///
/// # Errors
///
/// [`Error::BadSuperblock`] naming the record.
pub(crate) fn check_unowned(records: &[Rmap], startblock: u32, blockcount: u32) -> Result<()> {
    let (start, end) = (
        u64::from(startblock),
        u64::from(startblock) + u64::from(blockcount),
    );
    match records.iter().find(|r| {
        u64::from(r.startblock) < end && start < u64::from(r.startblock) + u64::from(r.blockcount)
    }) {
        Some(r) => Err(Error::BadSuperblock(format!(
            "free space lists group blocks {start}..{end}, and the reverse map says {} of them \
             from {} belong to {}",
            r.blockcount, r.startblock, r.owner
        ))),
        None => Ok(()),
    }
}

/// Remove the record for a freed extent.
///
/// The freed range may be all of a record or part of one. The kernel
/// keeps one record per contiguous run of one owner, so a directory whose
/// blocks happened to land side by side has them in one record, and
/// giving back one of them cuts the record in two around it — what
/// `xfs_rmap_unmap` does. A file's data keeps its offsets: the part after
/// the hole starts that much further into the file.
///
/// # What this refuses
///
/// A range no record of that owner and those flags contains whole: the
/// tree and the inode then disagree about who owns the blocks, and
/// trimming a record on a guess would hide that.
pub fn remove(records: &mut Vec<Rmap>, rec: Rmap) -> Result<()> {
    let start = u64::from(rec.startblock);
    let end = start + u64::from(rec.blockcount);
    let holds = |r: &Rmap| {
        let r_start = u64::from(r.startblock);
        r.owner == rec.owner
            && r.flags() == rec.flags()
            && r_start <= start
            && end <= r_start + u64::from(r.blockcount)
    };
    // A file can map one shared block at two offsets (#441), and then two
    // of its records hold the range: the one whose offset lines up is the
    // mapping being removed.
    let lines_up = |r: &Rmap| {
        r.is_reserved_owner()
            || r.offset & OFF_BMBT_BLOCK != 0
            || r.file_offset() + (start - u64::from(r.startblock)) == rec.file_offset()
    };
    let at = records
        .iter()
        .position(|r| holds(r) && lines_up(r))
        .or_else(|| records.iter().position(holds))
        .ok_or_else(|| {
            Error::UnsupportedFeature(format!(
                "freeing {} blocks at group block {} owned by {} but no reverse-mapping \
                 record of that owner holds them; the tree and the inode disagree about \
                 what this extent is",
                rec.blockcount, rec.startblock, rec.owner
            ))
        })?;
    let whole = records.remove(at);
    let whole_start = u64::from(whole.startblock);
    let whole_end = whole_start + u64::from(whole.blockcount);
    let mut put = at;
    if whole_start < start {
        records.insert(
            put,
            Rmap {
                blockcount: (start - whole_start) as u32,
                ..whole
            },
        );
        put += 1;
    }
    if end < whole_end {
        let skip = end - whole_start;
        let offset = if whole.is_reserved_owner() || whole.offset & OFF_BMBT_BLOCK != 0 {
            whole.offset
        } else {
            ((whole.offset & OFF_MASK) + skip) | whole.flags()
        };
        records.insert(
            put,
            Rmap {
                startblock: end as u32,
                blockcount: (whole_end - end) as u32,
                owner: whole.owner,
                offset,
            },
        );
    }
    // Where records overlap, the piece after a hole can belong behind
    // another owner's record. Without overlaps this changes nothing.
    records.sort_by_key(key_order);
    Ok(())
}

/// The order the kernel keeps reverse-mapping records in
/// (`xfs_rmapbt_cmp_two_keys`): start block, then owner compared unsigned,
/// then the offset with its fork and map-block flags but not
/// `OFF_UNWRITTEN`. Records only need more than the start block where
/// they overlap, which only shared blocks do.
fn key_order(r: &Rmap) -> (u32, u64, u64) {
    (r.startblock, r.owner as u64, r.offset & !OFF_UNWRITTEN)
}

/// Put an ownership record into a tree whose records may overlap, as every
/// record of a block shared through reflink does (#441).
///
/// [`insert`] refuses an overlap, because on a filesystem without shared
/// blocks one means two owners claim the same space. Here a data block
/// can have one record per mapping, so an overlap is refused only where
/// it cannot be a shared mapping: a reserved owner's or a map block's
/// record on either side, or the same owner mapping the same blocks at the
/// same file offset twice. A record the new one continues, or that
/// continues it, is joined to it, as the kernel's `xfs_rmap_map_shared`
/// does, wherever it sits in the order.
pub fn insert_shared(records: &mut Vec<Rmap>, rec: Rmap) -> Result<()> {
    let start = u64::from(rec.startblock);
    let end = start + u64::from(rec.blockcount);
    let metadata = |r: &Rmap| r.is_reserved_owner() || r.offset & OFF_BMBT_BLOCK != 0;
    if let Some(clash) = records.iter().find(|r| {
        let (r_start, r_end) = (
            u64::from(r.startblock),
            u64::from(r.startblock) + u64::from(r.blockcount),
        );
        r_start < end
            && start < r_end
            && (metadata(r)
                || metadata(&rec)
                || (r.owner == rec.owner
                    && r.flags() == rec.flags()
                    && i128::from(r.file_offset()) - i128::from(r.startblock)
                        == i128::from(rec.file_offset()) - i128::from(rec.startblock)))
    }) {
        return Err(Error::UnsupportedFeature(format!(
            "an extent at group block {} overlaps the reverse-mapping record for {}..{}              owned by {}, which no shared mapping can",
            rec.startblock,
            clash.startblock,
            u64::from(clash.startblock) + u64::from(clash.blockcount),
            clash.owner
        )));
    }
    let overflow = || {
        Error::UnsupportedFeature(
            "merging reverse-mapping records would overflow the block count".into(),
        )
    };
    let mut rec = rec;
    if let Some(i) = records.iter().position(|r| r.continues_into(&rec)) {
        let before = records.remove(i);
        rec = Rmap {
            blockcount: before
                .blockcount
                .checked_add(rec.blockcount)
                .ok_or_else(overflow)?,
            ..before
        };
    }
    if let Some(i) = records.iter().position(|r| rec.continues_into(r)) {
        let after = records.remove(i);
        rec.blockcount = rec
            .blockcount
            .checked_add(after.blockcount)
            .ok_or_else(overflow)?;
    }
    let at = records.partition_point(|r| key_order(r) < key_order(&rec));
    records.insert(at, rec);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(startblock: u32, blockcount: u32, owner: i64, offset: u64) -> Rmap {
        Rmap {
            startblock,
            blockcount,
            owner,
            offset,
        }
    }

    fn keys_of(records: &[Rmap]) -> (Rmap, Rmap) {
        let mut buf = vec![0u8; 2 * KEY];
        write_keys(&mut buf, 0, records);
        let key = |at: usize| Rmap {
            startblock: u32::from_be_bytes(buf[at..at + 4].try_into().unwrap()),
            blockcount: 0,
            owner: i64::from_be_bytes(buf[at + 4..at + 12].try_into().unwrap()),
            offset: u64::from_be_bytes(buf[at + 12..at + 20].try_into().unwrap()),
        };
        (key(0), key(KEY))
    }

    #[test]
    fn freeing_part_of_a_record_cuts_it_around_the_hole() {
        let mut records = vec![rec(10, 6, 131, 4)];
        remove(&mut records, rec(12, 1, 131, 6)).unwrap();
        assert_eq!(records, vec![rec(10, 2, 131, 4), rec(13, 3, 131, 7)]);
        remove(&mut records, rec(10, 2, 131, 4)).unwrap();
        remove(&mut records, rec(15, 1, 131, 9)).unwrap();
        assert_eq!(records, vec![rec(13, 2, 131, 7)]);
        let mut bmbt = vec![rec(40, 3, 95, OFF_BMBT_BLOCK)];
        remove(&mut bmbt, rec(41, 1, 95, OFF_BMBT_BLOCK)).unwrap();
        assert_eq!(
            bmbt,
            vec![
                rec(40, 1, 95, OFF_BMBT_BLOCK),
                rec(42, 1, 95, OFF_BMBT_BLOCK)
            ]
        );
        assert!(remove(&mut bmbt, rec(40, 1, 96, OFF_BMBT_BLOCK)).is_err());
        assert!(remove(&mut bmbt, rec(40, 2, 95, OFF_BMBT_BLOCK)).is_err());
    }

    /// Each rule of `xfs_rmapbt_init_high_key_from_rec`, one record at a
    /// time (#113).
    #[test]
    fn a_records_high_key_follows_the_kernels_rules() {
        let end = |r: Rmap| {
            let k = high_key(&r);
            (k.startblock, k.owner, k.offset)
        };
        // A file's data extent: block and offset both advance.
        assert_eq!(end(rec(10, 5, 95, 100)), (14, 95, 104));
        // A reserved owner: the offset stays where it is.
        assert_eq!(end(rec(0, 2, OWN_FS, 0)), (1, OWN_FS, 0));
        // A block of an inode's own map: likewise.
        assert_eq!(
            end(rec(40, 3, 95, OFF_BMBT_BLOCK)),
            (42, 95, OFF_BMBT_BLOCK)
        );
        // The flags ride along, outside the arithmetic.
        assert_eq!(
            end(rec(10, 3, 95, OFF_UNWRITTEN | OFF_ATTR_FORK | 7)),
            (12, 95, OFF_UNWRITTEN | OFF_ATTR_FORK | 9)
        );
        // A zero-length record ends where it starts instead of
        // underflowing.
        assert_eq!(end(rec(7, 0, 95, 3)), (7, 95, 3));
    }

    /// Over the kernel's own leaf the high key is its inode chunks' end,
    /// blocks 16..23 owned by -7, at offset ZERO: a reserved owner's
    /// offset does not advance. The old arithmetic wrote offset 7.
    #[test]
    fn the_kernel_leafs_high_key_keeps_the_reserved_owners_offset() {
        let (low, high) = keys_of(&kernel_leaf());
        assert_eq!((low.startblock, low.owner, low.offset), (0, -3, 0));
        assert_eq!((high.startblock, high.owner, high.offset), (23, -7, 0));
    }

    /// The maximum is taken in the kernel's key order, owner unsigned:
    /// at the same end block a reserved owner outranks every inode.
    #[test]
    fn the_high_key_is_the_maximum_in_the_kernels_order() {
        let records = [rec(0, 2, 95, 0), rec(1, 1, OWN_FS, 0)];
        let (low, high) = keys_of(&records);
        assert_eq!((low.startblock, low.owner, low.offset), (0, 95, 0));
        assert_eq!(
            (high.startblock, high.owner, high.offset),
            (1, OWN_FS, 0),
            "a signed comparison picked the inode"
        );
    }

    /// The kernel's own leaf, byte for byte, as `xfs_db` printed it for
    /// a freshly populated group. Six records: the filesystem's headers,
    /// the free-space trees twice, the inode tree, one file, and the
    /// inode chunks.
    fn kernel_leaf() -> Vec<Rmap> {
        vec![
            Rmap {
                startblock: 0,
                blockcount: 1,
                owner: -3,
                offset: 0,
            },
            Rmap {
                startblock: 1,
                blockcount: 2,
                owner: -5,
                offset: 0,
            },
            Rmap {
                startblock: 3,
                blockcount: 2,
                owner: -6,
                offset: 0,
            },
            Rmap {
                startblock: 5,
                blockcount: 7,
                owner: -5,
                offset: 0,
            },
            Rmap {
                startblock: 12,
                blockcount: 1,
                owner: 131,
                offset: 0,
            },
            Rmap {
                startblock: 16,
                blockcount: 8,
                owner: -7,
                offset: 0,
            },
        ]
    }

    fn v5_block(records: &[Rmap]) -> Vec<u8> {
        rebuild_leaf(&vec![0u8; 4096], records)
    }

    #[test]
    fn a_leaf_survives_being_read_and_written_back() {
        let want = kernel_leaf();
        let block = v5_block(&want);
        assert_eq!(leaf_records(&block, want.len() as u16), want);
    }

    /// The owner is signed. Read as unsigned, the reserved owners come
    /// back as enormous positive numbers and every comparison against
    /// them silently fails.
    #[test]
    fn the_reserved_owners_stay_negative() {
        let block = v5_block(&kernel_leaf());
        let read = leaf_records(&block, 6);
        assert_eq!(read[0].owner, -3, "the filesystem's own headers");
        assert_eq!(read[5].owner, -7, "the inode chunks");
    }

    #[test]
    fn a_new_extent_goes_in_start_block_order() {
        let mut records = kernel_leaf();
        insert(
            &mut records,
            Rmap {
                startblock: 13,
                blockcount: 2,
                owner: 140,
                offset: 0,
            },
        )
        .expect("insert");
        assert_eq!(records[5].startblock, 13);
        assert_eq!(records[6].startblock, 16, "and the rest keeps its order");
    }

    #[test]
    fn freeing_an_extent_takes_its_record_out() {
        let mut records = kernel_leaf();
        remove(
            &mut records,
            Rmap {
                startblock: 12,
                blockcount: 1,
                owner: 131,
                offset: 0,
            },
        )
        .expect("remove");
        assert_eq!(records.len(), 5);
        assert!(!records.iter().any(|r| r.owner == 131));
    }

    /// Refusals, each for a shape this driver does not produce and must
    /// not guess at.
    #[test]
    fn what_is_not_implemented_is_refused_rather_than_guessed() {
        // A partial free shortens or splits the record, as
        // `xfs_rmap_unmap` does; it is not a refusal any more (#367).
        let mut records = kernel_leaf();
        let whole = records.clone();
        remove(
            &mut records,
            Rmap {
                startblock: 16,
                blockcount: 4,
                owner: -7,
                offset: 0,
            },
        )
        .expect("a partial free");
        let held = |rs: &[Rmap], b: u32| {
            rs.iter()
                .any(|r| r.startblock <= b && b < r.startblock + r.blockcount)
        };
        assert!((16..20).all(|b| !held(&records, b)), "{records:?}");
        assert!(
            (0..64)
                .filter(|b| !(16..20).contains(b))
                .all(|b| held(&whole, b) == held(&records, b)),
            "only the freed blocks changed hands"
        );
        let mut records = whole;

        // A free with no matching record means the tree and the inode
        // disagree, which is not something to paper over.
        let err = remove(
            &mut records,
            Rmap {
                startblock: 99,
                blockcount: 1,
                owner: 131,
                offset: 0,
            },
        )
        .unwrap_err();
        assert!(
            format!("{err}").contains("no reverse-mapping record of that owner holds them"),
            "got: {err}"
        );

        // An allocation on top of an extent that is already owned.
        let err = insert(
            &mut records,
            Rmap {
                startblock: 17,
                blockcount: 1,
                owner: 200,
                offset: 0,
            },
        )
        .unwrap_err();
        assert!(format!("{err}").contains("overlaps"), "got: {err}");
    }

    /// Records of a shared block overlap, one per mapping, in the kernel's
    /// key order, and a mapping continuing one of its owner's records
    /// joins it even with another owner's record between them (#441).
    #[test]
    fn a_shared_block_has_a_record_per_mapping_in_key_order() {
        let mut records = vec![rec(10, 4, 131, 0), rec(20, 2, 132, 0)];
        insert_shared(&mut records, rec(10, 4, 140, 8)).unwrap();
        insert_shared(&mut records, rec(10, 2, 133, 0)).unwrap();
        assert_eq!(
            records,
            vec![
                rec(10, 4, 131, 0),
                rec(10, 2, 133, 0),
                rec(10, 4, 140, 8),
                rec(20, 2, 132, 0),
            ]
        );
        // 133 continues at block 12, file block 2: one record, placed
        // where its start sorts, past 131's record that starts there too.
        insert_shared(&mut records, rec(12, 3, 133, 2)).unwrap();
        assert_eq!(records[1], rec(10, 5, 133, 0), "{records:?}");
        assert!(records
            .windows(2)
            .all(|w| key_order(&w[0]) <= key_order(&w[1])));

        // Taking out one mapping of a shared block leaves the other.
        remove(&mut records, rec(10, 4, 140, 8)).unwrap();
        assert!(records.contains(&rec(10, 4, 131, 0)), "{records:?}");
        assert!(!records.iter().any(|r| r.owner == 140), "{records:?}");
    }

    /// A file mapping one shared block at two offsets has two records of
    /// its own over it, and removing one mapping removes the record whose
    /// offset is that mapping's (#441).
    #[test]
    fn removing_one_of_a_files_two_mappings_of_a_block_takes_the_matching_record() {
        let mut records = vec![rec(10, 2, 131, 0)];
        insert_shared(&mut records, rec(10, 2, 131, 50)).unwrap();
        assert_eq!(records, vec![rec(10, 2, 131, 0), rec(10, 2, 131, 50)]);
        remove(&mut records, rec(10, 2, 131, 50)).unwrap();
        assert_eq!(records, vec![rec(10, 2, 131, 0)]);
    }

    /// What no shared mapping can be is still refused: the same mapping
    /// twice, or anything over metadata.
    #[test]
    fn an_overlap_no_sharing_explains_is_refused() {
        let mut records = vec![rec(10, 4, 131, 0), rec(30, 1, OWN_INODES, 0)];
        let whole = records.clone();
        for clash in [
            rec(11, 1, 131, 1),
            rec(30, 1, 140, 0),
            rec(12, 1, OWN_AG, 0),
            rec(10, 1, 140, OFF_BMBT_BLOCK),
        ] {
            let err = insert_shared(&mut records, clash).unwrap_err();
            assert!(
                format!("{err}").contains("no shared mapping can"),
                "{clash:?}: {err}"
            );
            assert_eq!(records, whole);
        }
    }

    /// An allocation that continues its neighbour extends that record
    /// rather than adding another.
    ///
    /// Measured: the kernel grew a one-block file to four and the record
    /// went from `[12,1,131,0]` to `[12,4,131,0]`.
    #[test]
    fn an_extent_that_continues_its_neighbour_extends_it() {
        let mut records = kernel_leaf();
        insert(
            &mut records,
            Rmap {
                startblock: 13,
                blockcount: 3,
                owner: 131,
                offset: 1,
            },
        )
        .expect("a continuation merges");

        assert_eq!(records.len(), 6, "no record was added");
        let file = records.iter().find(|r| r.owner == 131).expect("the file");
        assert_eq!(
            (file.startblock, file.blockcount),
            (12, 4),
            "one record covering the whole run, as the kernel wrote it"
        );
    }

    /// A reserved owner has no file offset, so being next door is the
    /// whole test.
    ///
    /// This is what an inode chunk does: its blocks land beside the
    /// chunk before them, both owned by -7 and both at offset zero.
    /// Requiring the offsets to continue made `0 + 8 == 0` the question,
    /// which is false, so the merge went unnoticed until xfs_repair said
    /// `record 8 ... should be merged with previous record`.
    #[test]
    fn a_reserved_owner_merges_on_adjacency_alone() {
        let mut records = kernel_leaf();
        // The inode chunks run 16..24; a new chunk starts exactly there.
        insert(
            &mut records,
            Rmap {
                startblock: 24,
                blockcount: 8,
                owner: -7,
                offset: 0,
            },
        )
        .expect("a chunk beside a chunk merges");

        let chunks: Vec<_> = records.iter().filter(|r| r.owner == -7).collect();
        assert_eq!(chunks.len(), 1, "one record for the inode chunks, not two");
        assert_eq!((chunks[0].startblock, chunks[0].blockcount), (16, 16));
    }

    /// An extent that exactly fills the gap between two records of the
    /// same owner collapses all three.
    #[test]
    fn filling_a_gap_between_two_records_collapses_all_three() {
        let mut records = vec![
            Rmap {
                startblock: 0,
                blockcount: 4,
                owner: 200,
                offset: 0,
            },
            Rmap {
                startblock: 10,
                blockcount: 4,
                owner: 200,
                offset: 10,
            },
        ];
        insert(
            &mut records,
            Rmap {
                startblock: 4,
                blockcount: 6,
                owner: 200,
                offset: 4,
            },
        )
        .expect("the gap is filled");
        assert_eq!(records.len(), 1, "three runs became one");
        assert_eq!((records[0].startblock, records[0].blockcount), (0, 14));
    }

    #[test]
    fn a_four_kilobyte_root_holds_a_hundred_and_sixty_eight_records() {
        assert_eq!(capacity(4096), (4096 - 56) / 24);
        assert_eq!(capacity(4096), 168);
    }
}
