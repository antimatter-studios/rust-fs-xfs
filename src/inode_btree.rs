//! The inode B+trees: which inodes an allocation group holds, and which
//! of them are free.
//!
//! Inodes are allocated in **chunks** rather than one at a time, and a
//! group's `inobt` records where each chunk starts and which of its
//! inodes are in use. Creating a file means finding a free inode in a
//! chunk, or allocating a whole new chunk when none has one; removing a
//! file means giving one back. Nothing can create or unlink until these
//! can be read.
//!
//! A v5 filesystem also keeps a `finobt` holding **only** the chunks
//! that have a free inode left, so a create does not have to walk the
//! whole `inobt` to find one. The two must agree, which is what makes
//! them checkable against each other.
//!
//! # The record, and the thing that is not obvious about it
//!
//! Sixteen bytes, in every version. What is in the middle four depends
//! not on the format version but on a **feature bit**:
//!
//! ```text
//! v4, and v5 without sparse inodes
//!   0 u32 ir_startino
//!   4 u32 ir_freecount
//!   8 u64 ir_free        one bit per inode, set when free
//!
//! v5 with sparse inodes
//!   0 u32 ir_startino
//!   4 u16 ir_holemask    one bit per four inodes, set when absent
//!   6 u8  ir_count       inodes the chunk actually holds
//!   7 u8  ir_freecount
//!   8 u64 ir_free
//! ```
//!
//! That it follows the feature and not the version was not assumed. A v5
//! filesystem made with `-i sparse=0` writes `0000003d` where one made
//! with sparse inodes writes `0000403d` for the same 61 free inodes of
//! the same 64-inode chunk — the first a plain count, the second a hole
//! mask of zero, a count of 64 and a free count of 61 packed together.
//!
//! Reading the packed form on a filesystem that wrote the plain one
//! gives a chunk of 0 inodes with 61 of them free, which is not merely
//! wrong but self-contradictory — and the other way round gives a chunk
//! of 16,445 free inodes, which is refused here for the same reason.
//!
//! # What the fixtures cannot tell apart
//!
//! Worth stating, because it looked at first as though they could.
//!
//! For a chunk that is **full** — no holes, all 64 inodes present — the
//! two readings agree on everything that matters. The hole mask is zero
//! and the count is 64, which is what the plain branch assumes anyway,
//! and the free count survives being read as the low byte of a 32-bit
//! field. So a reader that ignored the feature bit and always took the
//! plain branch passes every check in `inode_btree_oracle`, because no
//! fixture holds a chunk that is genuinely sparse.
//!
//! Only a chunk with a hole in it distinguishes them, and producing one
//! means fragmenting a group hard enough that a whole chunk of inodes
//! cannot be allocated contiguously. Until a fixture does that, the
//! packed branch is exercised on real filesystems but the *distinction*
//! is not, and the guard above is what stands in for it: a plain read of
//! a packed record is refused rather than quietly truncated back into a
//! plausible number.

use crate::ag::Agi;
use crate::endian::{be16, be32, be64, le32, uuid_at};
use crate::error::{Error, Result};
use crate::superblock::{crc32c_with_zeroed_crc, Superblock};

/// `IABT` — inodes, v4.
pub const XFS_IBT_MAGIC: u32 = 0x4941_4254;
/// `IAB3` — inodes, v5.
pub const XFS_IBT_CRC_MAGIC: u32 = 0x4941_4233;
/// `FIBT` — free inodes, v4. The free-inode tree is a v5 feature, so
/// this exists for completeness rather than because it has been seen.
pub const XFS_FIBT_MAGIC: u32 = 0x4649_4254;
/// `FIB3` — free inodes, v5.
pub const XFS_FIBT_CRC_MAGIC: u32 = 0x4649_4233;

/// The v4 short-form header.
const V4_HEADER_LEN: usize = 16;
/// The v5 short-form header, which adds the block's address, a sequence
/// number, the UUID, the owning group and a checksum.
const V5_HEADER_LEN: usize = 56;

/// A record, in every version.
const RECORD_LEN: usize = 16;
/// A key is the starting inode alone.
const KEY_LEN: usize = 4;
/// A child pointer is an allocation-group block number.
const PTR_LEN: usize = 4;

/// Inodes in a full chunk, and the width of the free bitmap.
pub const INODES_PER_CHUNK: u8 = 64;

/// Inodes one hole-mask bit covers.
///
/// A chunk is sparse in units of four inodes rather than one, which is
/// why the mask is sixteen bits wide and not sixty-four.
pub const INODES_PER_HOLEMASK_BIT: u8 = 4;

/// A tree deeper than this is not a tree.
const MAX_LEVELS: u16 = 9;

mod offsets {
    pub const MAGIC: usize = 0;
    pub const LEVEL: usize = 4;
    pub const NUMRECS: usize = 6;
    pub const BLKNO: usize = 16;
    pub const UUID: usize = 32;
    pub const OWNER: usize = 48;
    pub const CRC: usize = 52;
}

/// Which of a group's two inode trees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    /// `inobt` — every chunk the group holds.
    All,
    /// `finobt` — only the chunks with a free inode left.
    WithFreeInodes,
}

impl Which {
    fn magic(self, v5: bool) -> u32 {
        match (self, v5) {
            (Which::All, true) => XFS_IBT_CRC_MAGIC,
            (Which::All, false) => XFS_IBT_MAGIC,
            (Which::WithFreeInodes, true) => XFS_FIBT_CRC_MAGIC,
            (Which::WithFreeInodes, false) => XFS_FIBT_MAGIC,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Which::All => "inobt",
            Which::WithFreeInodes => "finobt",
        }
    }
}

/// One chunk of inodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct InodeChunk {
    /// The chunk's first inode, relative to the allocation group.
    pub startino: u32,
    /// One bit per four inodes, set where the chunk has no blocks
    /// backing them. Always zero without sparse inodes.
    pub holemask: u16,
    /// How many inodes the chunk actually holds — 64 unless it is
    /// sparse.
    pub count: u8,
    /// How many of them are free.
    pub freecount: u8,
    /// One bit per inode, set when that inode is free.
    pub free: u64,
}

impl InodeChunk {
    /// Whether inode `n` of this chunk is free.
    ///
    /// # Panics
    ///
    /// If `n` is not below [`INODES_PER_CHUNK`].
    pub fn is_free(&self, n: u8) -> bool {
        assert!(
            n < INODES_PER_CHUNK,
            "a chunk holds {INODES_PER_CHUNK} inodes"
        );
        self.free & (1u64 << n) != 0
    }

    /// Whether inode `n` of this chunk exists at all.
    ///
    /// A sparse chunk has runs of four inodes with no blocks behind
    /// them. They read as free in [`InodeChunk::free`] and must not be
    /// handed out, which is the whole reason the mask is separate.
    pub fn exists(&self, n: u8) -> bool {
        assert!(
            n < INODES_PER_CHUNK,
            "a chunk holds {INODES_PER_CHUNK} inodes"
        );
        self.holemask & (1u16 << (n / INODES_PER_HOLEMASK_BIT)) == 0
    }

    /// The first inode that is both present and free, if any.
    pub fn first_free(&self) -> Option<u8> {
        (0..INODES_PER_CHUNK).find(|&n| self.exists(n) && self.is_free(n))
    }
}

/// Decode one record.
///
/// `sparse` selects between the two shapes of the middle four bytes; see
/// the module documentation for why it is the feature and not the
/// version that decides.
///
/// # Errors
///
/// [`Error::BadSuperblock`] if a plain free count is larger than a chunk
/// can hold. That is the shape a packed record takes when it is read
/// plainly — 61 free inodes of a 64-inode chunk pack to `0x0000403d`,
/// which reads plainly as 16,445 — so refusing it turns the one
/// misreading the arithmetic below would not otherwise catch into an
/// error rather than a silent truncation back to a plausible number.
pub(crate) fn record(buf: &[u8], at: usize, sparse: bool) -> Result<InodeChunk> {
    let startino = be32(buf, at);
    let free = be64(buf, at + 8);
    if sparse {
        let chunk = InodeChunk {
            startino,
            holemask: be16(buf, at + 4),
            count: buf[at + 6],
            freecount: buf[at + 7],
            free,
        };
        check_counts(&chunk)?;
        return Ok(chunk);
    }

    let freecount = be32(buf, at + 4);
    if freecount > u32::from(INODES_PER_CHUNK) {
        return Err(Error::BadSuperblock(format!(
            "an inode chunk at {startino} claims {freecount} free inodes, more than the              {INODES_PER_CHUNK} a chunk holds — which is what a packed record looks like              when it is read as a plain one"
        )));
    }
    let chunk = InodeChunk {
        startino,
        holemask: 0,
        count: INODES_PER_CHUNK,
        freecount: freecount as u8,
        free,
    };
    check_counts(&chunk)?;
    Ok(chunk)
}

/// A chunk record as the checker reads it (#393): its free count taken
/// from its free mask, with what the record itself said when that
/// disagrees.
///
/// The record's identity — first inode, hole mask, free mask — is what
/// says which inodes it covers and which are free, and a free count beside
/// it that disagrees is `inobt.chunk-count`, a fault in that record alone.
/// Refusing the whole record instead, as [`record`] must for a writer,
/// would leave every inode in the chunk unread and the scan partial.
///
/// # Errors
///
/// What [`record`] refuses for any other reason: an inode count no chunk
/// can have, or a packed record read as a plain one.
pub(crate) fn record_counted(
    buf: &[u8],
    at: usize,
    sparse: bool,
) -> Result<(InodeChunk, Option<String>)> {
    match record(buf, at, sparse) {
        Ok(chunk) => Ok((chunk, None)),
        Err(e) => {
            let mut chunk = InodeChunk {
                startino: be32(buf, at),
                holemask: if sparse { be16(buf, at + 4) } else { 0 },
                count: if sparse {
                    buf[at + 6]
                } else {
                    INODES_PER_CHUNK
                },
                freecount: 0,
                free: be64(buf, at + 8),
            };
            if !sparse && be32(buf, at + 4) > u32::from(INODES_PER_CHUNK) {
                return Err(e);
            }
            chunk.freecount = (0..INODES_PER_CHUNK)
                .filter(|&n| chunk.exists(n) && chunk.is_free(n))
                .count() as u8;
            check_counts(&chunk)?;
            Ok((chunk, Some(e.to_string())))
        }
    }
}

/// Refuse a chunk record whose counts disagree with its masks (#314), as
/// the kernel's `xfs_inobt_check_irec` does: between 4 and 64 inodes, and a
/// free count equal to the free bits of the inodes the chunk has.
///
/// The free count is what a create decrements and an unlink increments, and
/// the free mask is what chooses the inode. A record whose two disagree
/// would be rewritten with the disagreement carried forward, or, with a
/// count of zero beside a free bit, decremented through zero.
fn check_counts(chunk: &InodeChunk) -> Result<()> {
    let start = chunk.startino;
    if chunk.count < INODES_PER_HOLEMASK_BIT || chunk.count > INODES_PER_CHUNK {
        return Err(Error::BadSuperblock(format!(
            "the inode chunk at {start} claims {} inodes, where a chunk holds between \
             {INODES_PER_HOLEMASK_BIT} and {INODES_PER_CHUNK}",
            chunk.count
        )));
    }
    let holes = (0..INODES_PER_CHUNK / INODES_PER_HOLEMASK_BIT)
        .filter(|bit| chunk.holemask & (1u16 << bit) != 0)
        .fold(0u64, |m, bit| {
            m | (((1u64 << INODES_PER_HOLEMASK_BIT) - 1) << (bit * INODES_PER_HOLEMASK_BIT))
        });
    let free = (chunk.free & !holes).count_ones();
    if u32::from(chunk.freecount) != free {
        return Err(Error::BadSuperblock(format!(
            "the inode chunk at {start} counts {} free inodes, but its free mask has {free}",
            chunk.freecount
        )));
    }
    Ok(())
}

/// What tells one inode tree from the other, for the shared descent and
/// the shared layout in [`crate::ag_btree`].
///
/// A key is the chunk's first inode alone: four bytes, where a record is
/// sixteen.
pub fn shape(which: Which, is_v5: bool) -> crate::ag_btree::Shape {
    let _ = is_v5;
    let (name, magic_v4, magic_v5) = match which {
        Which::All => ("inobt", XFS_IBT_MAGIC, XFS_IBT_CRC_MAGIC),
        Which::WithFreeInodes => ("finobt", XFS_FIBT_MAGIC, XFS_FIBT_CRC_MAGIC),
    };
    crate::ag_btree::Shape {
        name,
        magic_v4: Some(magic_v4),
        magic_v5,
        record_len: RECORD_LEN,
        key_len: KEY_LEN,
        overlapping: false,
    }
}

/// One chunk record written at `at` bytes into `buf`.
///
/// `sparse` selects between the two shapes of the middle four bytes, the
/// same way [`record`] does when reading them: it is the feature that
/// decides, not the format version.
pub fn encode(buf: &mut [u8], at: usize, chunk: &InodeChunk, sparse: bool) {
    buf[at..at + 4].copy_from_slice(&chunk.startino.to_be_bytes());
    if sparse {
        buf[at + 4..at + 6].copy_from_slice(&chunk.holemask.to_be_bytes());
        buf[at + 6] = chunk.count;
        buf[at + 7] = chunk.freecount;
    } else {
        buf[at + 4..at + 8].copy_from_slice(&u32::from(chunk.freecount).to_be_bytes());
    }
    buf[at + 8..at + 16].copy_from_slice(&chunk.free.to_be_bytes());
}

/// The key that stands for a chunk in a node: its first inode.
pub fn encode_key(buf: &mut [u8], at: usize, chunk: &InodeChunk) {
    buf[at..at + 4].copy_from_slice(&chunk.startino.to_be_bytes());
}

/// A header that has been read and checked.
struct Node {
    level: u16,
    numrecs: u16,
    body: usize,
    maxrecs: usize,
}

fn parse_block(
    buf: &[u8],
    sb: &Superblock,
    which: Which,
    agno: u32,
    agblock: u32,
    expect_level: u16,
) -> Result<Node> {
    let header = if sb.is_v5() {
        V5_HEADER_LEN
    } else {
        V4_HEADER_LEN
    };
    let what = which.name();
    if buf.len() < header {
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: {what} block {agblock} is {} bytes, shorter than its {header}-byte header",
            buf.len()
        )));
    }

    let want = which.magic(sb.is_v5());
    let magic = be32(buf, offsets::MAGIC);
    if magic != want {
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: {what} block {agblock} has magic {magic:#010x}, expected {want:#010x}"
        )));
    }

    if sb.is_v5() {
        if le32(buf, offsets::CRC) != crc32c_with_zeroed_crc(buf, offsets::CRC) {
            return Err(Error::ChecksumMismatch {
                what: "inode btree block",
                block: u64::from(agblock),
            });
        }
        if uuid_at(buf, offsets::UUID) != sb.meta_uuid {
            return Err(Error::BlockIdentityMismatch {
                what: "inode btree block",
                expected: u64::from(agblock),
                found: u64::MAX,
            });
        }
        let owner = be32(buf, offsets::OWNER);
        if owner != agno {
            return Err(Error::BlockIdentityMismatch {
                what: "inode btree block owner",
                expected: u64::from(agno),
                found: u64::from(owner),
            });
        }
        let stated = be64(buf, offsets::BLKNO);
        let expected = crate::alloc_btree::expected_blkno(sb, agno, agblock);
        if stated != expected {
            return Err(Error::BlockIdentityMismatch {
                what: "inode btree block address",
                expected,
                found: stated,
            });
        }
    }

    let level = be16(buf, offsets::LEVEL);
    if level != expect_level {
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: {what} block {agblock} is at level {level}, but its parent points to \
             it as level {expect_level}"
        )));
    }

    let space = buf.len() - header;
    let per = if level == 0 {
        RECORD_LEN
    } else {
        KEY_LEN + PTR_LEN
    };
    let max = space / per;
    let numrecs = be16(buf, offsets::NUMRECS);
    if usize::from(numrecs) > max {
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: {what} block {agblock} claims {numrecs} records but has room for {max}"
        )));
    }

    Ok(Node {
        level,
        numrecs,
        body: header,
        maxrecs: max,
    })
}

/// Collect every chunk in one of a group's inode trees, in the order the
/// tree keeps them — by starting inode.
///
/// # Errors
///
/// As [`crate::alloc_btree::walk`], and whatever `read_agblock` returns.
pub fn walk<F>(
    sb: &Superblock,
    which: Which,
    agno: u32,
    root: u32,
    levels: u32,
    mut read_agblock: F,
) -> Result<Vec<InodeChunk>>
where
    F: FnMut(u32) -> Result<Vec<u8>>,
{
    if levels == 0 || levels > u32::from(MAX_LEVELS) {
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: {} claims {levels} levels, which is not a tree",
            which.name()
        )));
    }
    let sparse = sb.has_sparse_inodes();

    let mut out = Vec::new();
    let mut stack = vec![(root, (levels - 1) as u16)];
    // A tree inside an allocation group cannot have more blocks than
    // the group has. `MAX_LEVELS` bounds depth only, and depth is not
    // fan-out: see the note in `alloc_btree::walk`.
    let mut budget = u64::from(sb.agblocks).max(64);

    while let Some((agblock, expect_level)) = stack.pop() {
        budget = budget.checked_sub(1).ok_or_else(|| {
            Error::BadSuperblock(format!(
                "AG {agno}: the walk visited more blocks than the group holds; the \
                 tree points back into itself"
            ))
        })?;
        let buf = read_agblock(agblock)?;
        let node = parse_block(&buf, sb, which, agno, agblock, expect_level)?;

        if node.level == 0 {
            let end = node.body + usize::from(node.numrecs) * RECORD_LEN;
            if end > buf.len() {
                return Err(Error::BadSuperblock(format!(
                    "AG {agno}: {} leaf {agblock} needs {end} bytes for its {} records but is \
                     only {} long",
                    which.name(),
                    node.numrecs,
                    buf.len()
                )));
            }
            for i in 0..usize::from(node.numrecs) {
                out.push(record(&buf, node.body + i * RECORD_LEN, sparse)?);
            }
            continue;
        }

        // The pointers begin after room for the maximum number of keys,
        // not after the keys in use.
        let first = node.body + node.maxrecs * KEY_LEN;
        let end = first + usize::from(node.numrecs) * PTR_LEN;
        if end > buf.len() {
            return Err(Error::BadSuperblock(format!(
                "AG {agno}: {} node {agblock} needs {end} bytes for its pointer array but is \
                 only {} long",
                which.name(),
                buf.len()
            )));
        }
        for i in (0..usize::from(node.numrecs)).rev() {
            stack.push((be32(&buf, first + i * PTR_LEN), node.level - 1));
        }
    }

    Ok(out)
}

/// Walk the tree an allocation-group inode header points at.
///
/// Returns `None` for the free-inode tree on a filesystem that has none,
/// which is every v4 filesystem and any v5 one made without `finobt`.
///
/// # Errors
///
/// As [`walk`].
pub fn walk_from_agi<F>(
    sb: &Superblock,
    agi: &Agi,
    which: Which,
    read_agblock: F,
) -> Result<Option<Vec<InodeChunk>>>
where
    F: FnMut(u32) -> Result<Vec<u8>>,
{
    let (root, levels) = match which {
        Which::All => (agi.root, agi.level),
        Which::WithFreeInodes => {
            if !sb.has_finobt() || agi.free_level == 0 {
                return Ok(None);
            }
            (agi.free_root, agi.free_level)
        }
    };
    walk(sb, which, agi.seqno, root, levels, read_agblock).map(Some)
}

/// The chunk record `xfs_imap_lookup` finds for group-relative inode
/// `agino`: one root-to-leaf descent of the group's inode tree for the
/// record with the greatest start at or below it (`xfs_inobt_lookup` with
/// `XFS_LOOKUP_LE`). Whether that chunk holds the inode is the caller's
/// question; Linux refuses when it does not.
///
/// Reads only the blocks on the path, not the free-inode tree, and does not
/// keep them: for a reader that needs one chunk, not a writer (#676).
///
/// # Errors
///
/// As [`crate::ag_btree::lookup_le`], and as [`record`] for the record found.
pub(crate) fn lookup<F>(
    sb: &Superblock,
    agi: &Agi,
    agino: u32,
    read_agblock: F,
) -> Result<Option<InodeChunk>>
where
    F: FnMut(u32) -> Result<Vec<u8>>,
{
    let sparse = sb.has_sparse_inodes();
    crate::ag_btree::lookup_le(
        sb,
        shape(Which::All, sb.is_v5()),
        agi.seqno,
        agi.root,
        agi.level,
        u64::from(agino),
        read_agblock,
        |buf, at| u64::from(be32(buf, at)),
        |buf, at| record(buf, at, sparse),
    )?
    .transpose()
}

// ---------------------------------------------------------------------
// Editing a group's inode trees
// ---------------------------------------------------------------------

/// One group's inode trees, read once and written back once.
///
/// The same shape as [`crate::group_write::GroupAlloc`], for the other
/// pair of trees: the inode tree, which holds every chunk, and the
/// free-inode tree, which holds the chunks with a free inode in them.
/// Both hang off the AGI rather than the AGF.
///
/// WHY ONE TYPE RATHER THAN EACH CALLER'S OWN. `create` and `unlink`
/// each read these trees, checked their depth, edited a chunk and wrote
/// the roots back -- separately, and identically, and both refusing any
/// tree more than one block deep. A 4 KiB root holds 252 chunk records,
/// which is 16,128 inodes, so a filesystem of any size has a deeper one
/// and neither could write to it.
pub struct Trees<'a> {
    sb: &'a Superblock,
    device: &'a dyn fs_core::BlockRead,
    agno: u32,
    ag_start: u64,
    agi_raw: Vec<u8>,
    agi: Agi,
    /// Every chunk in the group, in inode order.
    chunks: Vec<InodeChunk>,
    inobt_blocks: Vec<u32>,
    /// Empty where the filesystem has no free-inode tree, which
    /// `mkfs.xfs -m finobt=0` makes and is ordinary.
    finobt_blocks: Vec<u32>,
    before: std::collections::HashMap<u32, Vec<u8>>,
    /// What the header's counters should say afterwards, where the
    /// caller has decided: allocated inodes, free inodes, and the chunk
    /// most recently made.
    counts: Option<(u32, u32, Option<u32>)>,
    changed: bool,
}

/// Whether an inode chunk record may start at `startino`: the first inode
/// of a block, in a block aligned to `sb_inoalignmt` where the volume
/// records one and keeps to it ([`Superblock::has_inode_alignment`], #678).
///
/// Not a multiple of [`INODES_PER_CHUNK`]: `mkfs.xfs -i sparse=0` puts the
/// first chunk at inode 96, block 12 of a four-block alignment, and the
/// kernel and `xfs_repair` both take it. A sparse volume's records start
/// on the same alignment; `sb_spino_align` is the grain of what is
/// allocated inside one.
pub(crate) fn chunk_start_aligned(sb: &Superblock, startino: u32) -> bool {
    startino.is_multiple_of(u32::from(sb.inopblock))
        && (sb.inoalignmt == 0
            || !sb.has_inode_alignment()
            || (startino >> sb.inopblog).is_multiple_of(sb.inoalignmt))
}

/// Refuse a chunk record that does not start on a chunk boundary inside
/// its group (#314).
///
/// A create takes `startino + n` as the new inode's number, so a chunk that
/// starts anywhere else builds the new file on a slot it does not own. The
/// kernel's `xfs_inobt_check_irec` requires the chunk's first and last
/// inode inside the group, past its headers (`xfs_verify_agino`); where it
/// may start is [`chunk_start_aligned`].
///
/// # Errors
///
/// [`Error::BadSuperblock`] naming the first chunk that fails.
pub(crate) fn check_chunk_starts(
    sb: &Superblock,
    agno: u32,
    length: u32,
    chunks: &[InodeChunk],
) -> Result<()> {
    let first_block = u64::from(crate::agfl::last_header_block(sb)) + 1;
    for chunk in chunks {
        let start = u64::from(chunk.startino);
        let last = start + u64::from(INODES_PER_CHUNK) - 1;
        let why = if !chunk_start_aligned(sb, chunk.startino) {
            "is not on a chunk boundary"
        } else if start >> sb.inopblog < first_block {
            "is on the group's headers"
        } else if last >> sb.inopblog >= u64::from(length) {
            "runs past the end of the group"
        } else {
            continue;
        };
        return Err(Error::BadSuperblock(format!(
            "AG {agno}: the inode chunk at {start} {why}, so it does not describe inodes \
             in a group of {length} blocks"
        )));
    }
    Ok(())
}

impl<'a> Trees<'a> {
    /// Read the group's inode header and both its trees, at whatever
    /// depth they are.
    pub fn open(sb: &'a Superblock, device: &'a dyn fs_core::BlockRead, agno: u32) -> Result<Self> {
        let blocksize = u64::from(sb.blocksize);
        let sector = u64::from(sb.sectsize);
        let ag_start = u64::from(agno) * u64::from(sb.agblocks) * blocksize;

        let mut agi_raw = vec![0u8; sb.sectsize as usize];
        device.read_at(ag_start + sector * 2, &mut agi_raw)?;
        let agi = Agi::parse(&agi_raw, sb, agno)?;

        // The group's length, which every chunk has to lie within.
        let mut agf_raw = vec![0u8; sb.sectsize as usize];
        device.read_at(ag_start + sector, &mut agf_raw)?;
        let agf = crate::ag::Agf::parse(&agf_raw, sb, agno)?;

        let mut before: std::collections::HashMap<u32, Vec<u8>> = std::collections::HashMap::new();
        let mut read = |agblock: u32| -> Result<Vec<u8>> {
            let mut raw = vec![0u8; sb.blocksize as usize];
            device.read_at(ag_start + u64::from(agblock) * blocksize, &mut raw)?;
            Ok(raw)
        };

        let sparse = sb.has_sparse_inodes();
        let (chunks, inobt_blocks) = crate::ag_btree::walk_blocks(
            sb,
            shape(Which::All, sb.is_v5()),
            agno,
            agi.root,
            agi.level,
            &mut read,
            // A REFUSED RECORD REFUSES THE OPEN (#314). This used to put an
            // all-zero chunk in its place, which the trees were then laid
            // out again with -- writing a chunk at inode 0 over the one this
            // could not read.
            move |buf, at| record(buf, at, sparse),
        )?;
        let chunks = chunks.into_iter().collect::<Result<Vec<_>>>()?;

        let finobt_blocks = if sb.has_finobt() && agi.free_level > 0 {
            let (_, blocks) = crate::ag_btree::walk_blocks(
                sb,
                shape(Which::WithFreeInodes, sb.is_v5()),
                agno,
                agi.free_root,
                agi.free_level,
                &mut read,
                |_buf, _at| (),
            )?;
            blocks
        } else {
            Vec::new()
        };

        // Where each chunk starts, before a create builds on it.
        check_chunk_starts(sb, agno, agf.length, &chunks)?;

        for &agblock in inobt_blocks.iter().chain(finobt_blocks.iter()) {
            let mut raw = vec![0u8; sb.blocksize as usize];
            device.read_at(ag_start + u64::from(agblock) * blocksize, &mut raw)?;
            before.insert(agblock, raw);
        }

        Ok(Trees {
            sb,
            device,
            agno,
            ag_start,
            agi_raw,
            agi,
            chunks,
            inobt_blocks,
            finobt_blocks,
            before,
            counts: None,
            changed: false,
        })
    }

    /// The group's inode header as it was read.
    pub fn agi(&self) -> &Agi {
        &self.agi
    }

    /// Every chunk in the group, in inode order.
    pub fn chunks(&self) -> &[InodeChunk] {
        &self.chunks
    }

    /// The chunks, to be edited.
    ///
    /// Whatever the caller does to them, both trees are laid out again
    /// from what is left: the free-inode tree is the chunks with a free
    /// inode in them, so it follows rather than being maintained
    /// separately.
    pub fn chunks_mut(&mut self) -> &mut Vec<InodeChunk> {
        self.changed = true;
        &mut self.chunks
    }

    /// What the group's counters should say afterwards.
    ///
    /// `newino` names the most recently allocated chunk and moves only
    /// when one is made; `None` leaves it as it was.
    pub fn set_counts(&mut self, count: u32, freecount: u32, newino: Option<u32>) {
        self.counts = Some((count, freecount, newino));
        self.changed = true;
    }

    /// The buffer items: the group's inode header, every block of either
    /// tree whose bytes changed, and the group's free space where a tree
    /// grew or shrank.
    ///
    /// One item per buffer however many edits there were. Nothing is
    /// written; the items are the change, and the caller puts them in a
    /// record. An operation that also allocates in the group passes its
    /// allocator to [`Trees::into_items_in`] instead, so the group's
    /// header is logged once.
    pub fn into_items(self) -> Result<Vec<crate::buf_write::BufferItem>> {
        let mut allocations = crate::group_write::Allocations::new();
        let mut items = self.into_items_in(&mut allocations)?;
        items.extend(allocations.into_items()?);
        Ok(items)
    }

    /// [`Trees::into_items`], with the blocks a tree grows by taken from
    /// `group`, and those it shrinks by given back to it, which logs them.
    pub(crate) fn into_items_in(
        mut self,
        allocations: &mut crate::group_write::Allocations<'a>,
    ) -> Result<Vec<crate::buf_write::BufferItem>> {
        use crate::ag::offsets::agi;
        use crate::format::log_items::buf_log_format::buf_type::BLFT_AGI;
        use crate::log::BBSIZE;

        if !self.changed {
            return Ok(Vec::new());
        }
        let mut source = crate::group_write::InodeTreeBlocks {
            allocations,
            sb: self.sb,
            device: self.device,
            agno: self.agno,
        };

        let sparse = self.sb.has_sparse_inodes();
        let mut items = Vec::new();

        let chunks = std::mem::take(&mut self.chunks);
        let held = std::mem::take(&mut self.inobt_blocks);
        let inobt_blocks = crate::ag_btree::relay(
            self.sb,
            self.device,
            self.ag_start,
            shape(Which::All, self.sb.is_v5()),
            self.agno,
            &chunks,
            &held,
            &self.before,
            &mut source,
            |buf, at, chunk: &InodeChunk| encode(buf, at, chunk, sparse),
            |buf: &mut [u8], at, under: &[InodeChunk]| encode_key(buf, at, &under[0]),
            &mut items,
        )?;

        // The free-inode tree follows from the chunks rather than being
        // kept beside them: it holds exactly those with a free inode.
        let with_free: Vec<InodeChunk> =
            chunks.iter().copied().filter(|c| c.freecount > 0).collect();
        let held = std::mem::take(&mut self.finobt_blocks);
        let finobt_blocks = if held.is_empty() {
            Vec::new()
        } else {
            crate::ag_btree::relay(
                self.sb,
                self.device,
                self.ag_start,
                shape(Which::WithFreeInodes, self.sb.is_v5()),
                self.agno,
                &with_free,
                &held,
                &self.before,
                &mut source,
                |buf, at, chunk: &InodeChunk| encode(buf, at, chunk, sparse),
                |buf: &mut [u8], at, under: &[InodeChunk]| encode_key(buf, at, &under[0]),
                &mut items,
            )?
        };

        let mut new_agi = self.agi_raw.clone();
        let put = |buf: &mut [u8], at: usize, v: u32| {
            buf[at..at + 4].copy_from_slice(&v.to_be_bytes());
        };
        let level_of = |blocks: &[u32], which: Which, records: usize| -> Result<u32> {
            let plan = crate::ag_btree::plan(
                shape(which, self.sb.is_v5()),
                self.sb.blocksize,
                self.sb.is_v5(),
                records,
            )?;
            // THE DEPTH STAMPED INTO agi_level COMES FROM THIS PLAN.
            // If a re-derived plan disagrees with the blocks the tree
            // was actually laid out over, the group header records a
            // depth that does not match the disk. `debug_assert_eq!`
            // never ran: nothing here builds in debug.
            if plan.iter().sum::<usize>() != blocks.len() {
                return Err(Error::Internal(format!(
                    "a re-derived plan covers {} blocks but the tree was laid out \
                         over {}",
                    plan.iter().sum::<usize>(),
                    blocks.len()
                )));
            }
            Ok(plan.len() as u32)
        };
        put(
            &mut new_agi,
            agi::ROOT,
            *inobt_blocks.last().expect("a tree has a root"),
        );
        put(
            &mut new_agi,
            agi::LEVEL,
            level_of(&inobt_blocks, Which::All, chunks.len())?,
        );
        if !finobt_blocks.is_empty() {
            put(
                &mut new_agi,
                agi::FREE_ROOT,
                *finobt_blocks.last().expect("a tree has a root"),
            );
            put(
                &mut new_agi,
                agi::FREE_LEVEL,
                level_of(&finobt_blocks, Which::WithFreeInodes, with_free.len())?,
            );
        }
        // How many blocks each tree has, where the filesystem keeps count
        // (`inobtcount`): a tree that grew or shrank changes it, and
        // `xfs_repair` checks it against the tree (#423).
        if self.sb.features_ro_compat & crate::superblock::ro_compat::INOBTCNT != 0 {
            let iblocks = agi::FREE_LEVEL + 4;
            put(&mut new_agi, iblocks, inobt_blocks.len() as u32);
            put(&mut new_agi, iblocks + 4, finobt_blocks.len() as u32);
        }
        if let Some((count, freecount, newino)) = self.counts {
            put(&mut new_agi, agi::COUNT, count);
            put(&mut new_agi, agi::FREECOUNT, freecount);
            if let Some(newino) = newino {
                put(&mut new_agi, agi::NEWINO, newino);
            }
        }
        // The checksum is left stale on purpose — recovery recomputes it.

        let ag_bb = self.ag_start / BBSIZE as u64;
        let sector = u64::from(self.sb.sectsize);
        items.insert(
            0,
            crate::group_write::changed_chunks(
                ag_bb + sector * 2 / BBSIZE as u64,
                &self.agi_raw,
                new_agi,
                BLFT_AGI,
            ),
        );

        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A v5 superblock with 4 KiB blocks of eight 512-byte inodes, whose
    /// inode chunks align to `inoalignmt` blocks.
    fn sb_aligned(inoalignmt: u32) -> Superblock {
        let mut b = vec![0u8; 512];
        b[0..4].copy_from_slice(&crate::superblock::XFS_SB_MAGIC.to_be_bytes());
        b[4..8].copy_from_slice(&4096u32.to_be_bytes()); // blocksize
        b[8..16].copy_from_slice(&102_400u64.to_be_bytes()); // dblocks
        b[56..64].copy_from_slice(&96u64.to_be_bytes()); // rootino
        b[84..88].copy_from_slice(&51_200u32.to_be_bytes()); // agblocks
        b[88..92].copy_from_slice(&2u32.to_be_bytes()); // agcount
        let versionnum = 5u16 | crate::superblock::version_flags::MOREBITSBIT;
        b[100..102].copy_from_slice(&versionnum.to_be_bytes());
        b[102..104].copy_from_slice(&512u16.to_be_bytes()); // sectsize
        b[104..106].copy_from_slice(&512u16.to_be_bytes()); // inodesize
        b[106..108].copy_from_slice(&8u16.to_be_bytes()); // inopblock
        b[120] = 12; // blocklog
        b[121] = 9; // sectlog
        b[122] = 9; // inodelog
        b[123] = 3; // inopblog
        b[124] = 16; // agblklog
        let crc = crate::superblock::crc32c_with_zeroed_crc(&b, 224);
        b[224..228].copy_from_slice(&crc.to_le_bytes());
        let mut sb = Superblock::parse(&b).expect("v5 superblock");
        sb.inoalignmt = inoalignmt;
        sb
    }

    fn chunk_at(startino: u32) -> InodeChunk {
        InodeChunk {
            startino,
            holemask: 0,
            count: INODES_PER_CHUNK,
            freecount: 0,
            free: 0,
        }
    }

    /// `mkfs.xfs -i sparse=0` puts the first chunk at inode 96: block 12,
    /// on the four-block alignment it records, and not a multiple of 64.
    /// `xfs_repair` and the kernel take it; a chunk off its inode block, or
    /// on a block the alignment does not allow, is still refused.
    #[test]
    fn a_chunk_starts_where_the_superblock_aligns_it() {
        let sb = sb_aligned(4);
        assert!(check_chunk_starts(&sb, 0, 51_200, &[chunk_at(96)]).is_ok());
        assert!(check_chunk_starts(&sb, 0, 51_200, &[chunk_at(97)]).is_err());
        assert!(check_chunk_starts(&sb, 0, 51_200, &[chunk_at(104)]).is_err());
        let unaligned = sb_aligned(0);
        assert!(check_chunk_starts(&unaligned, 0, 51_200, &[chunk_at(104)]).is_ok());
    }

    /// The alignment is in force only where Linux's `xfs_has_align` says
    /// so: on every v5 volume, and on a v4 one with the align bit set
    /// (#678). A v4 volume with the bit clear keeps whatever its
    /// `sb_inoalignmt` says, and the kernel places and finds its chunks
    /// without it (`xfs_ialloc_setup_geometry` sets `cluster_align` to 1),
    /// so a chunk off that alignment is ordinary there.
    #[test]
    fn the_alignment_applies_only_where_the_volume_has_it() {
        let flags = crate::superblock::version_flags::MOREBITSBIT;
        let mut v4 = sb_aligned(4);
        v4.versionnum = 4 | flags;
        assert!(!v4.is_v5());
        assert!(check_chunk_starts(&v4, 0, 51_200, &[chunk_at(104)]).is_ok());
        assert!(check_chunk_starts(&v4, 0, 51_200, &[chunk_at(97)]).is_err());

        v4.versionnum |= crate::superblock::version_flags::ALIGNBIT;
        assert!(check_chunk_starts(&v4, 0, 51_200, &[chunk_at(96)]).is_ok());
        assert!(check_chunk_starts(&v4, 0, 51_200, &[chunk_at(104)]).is_err());

        // v5 is aligned with or without the bit.
        let v5 = sb_aligned(4);
        assert_eq!(
            v5.versionnum & crate::superblock::version_flags::ALIGNBIT,
            0
        );
        assert!(check_chunk_starts(&v5, 0, 51_200, &[chunk_at(104)]).is_err());
    }

    /// The same 61 free inodes of the same chunk, written both ways.
    ///
    /// These are the bytes two real filesystems hold — one made with
    /// sparse inodes and one with `-i sparse=0` — and reading either with
    /// the other's rule is what this is here to stop.
    #[test]
    fn the_two_record_shapes_are_not_interchangeable() {
        let mut sparse_bytes = [0u8; RECORD_LEN];
        sparse_bytes[0..4].copy_from_slice(&128u32.to_be_bytes());
        sparse_bytes[4..8].copy_from_slice(&0x0000_403du32.to_be_bytes());
        sparse_bytes[8..16].copy_from_slice(&0xffff_ffff_ffff_fff8u64.to_be_bytes());

        let mut plain_bytes = [0u8; RECORD_LEN];
        plain_bytes[0..4].copy_from_slice(&128u32.to_be_bytes());
        plain_bytes[4..8].copy_from_slice(&61u32.to_be_bytes());
        plain_bytes[8..16].copy_from_slice(&0xffff_ffff_ffff_fff8u64.to_be_bytes());

        let sparse = record(&sparse_bytes, 0, true).expect("a packed record");
        assert_eq!(sparse.count, 64);
        assert_eq!(sparse.freecount, 61);
        assert_eq!(sparse.holemask, 0);

        let plain = record(&plain_bytes, 0, false).expect("a plain record");
        assert_eq!(plain.count, 64);
        assert_eq!(plain.freecount, 61);
        assert_eq!(plain.holemask, 0);

        // Both describe the same chunk, which is the point: for a full
        // chunk the two encodings carry the same facts.
        assert_eq!(sparse, plain, "the same chunk, however it was written");

        // Read with the wrong rule they do not. The plain bytes read as
        // packed give a chunk of no inodes at all, and that
        // self-contradiction is refused as the record is decoded (#314)
        // rather than left for a later check to notice.
        assert!(
            record(&plain_bytes, 0, true).is_err(),
            "a chunk of no inodes, which is the self-contradiction that gives it away"
        );

        // The other direction is the one that would otherwise pass
        // quietly. A packed record read plainly claims 16,445 free
        // inodes, and truncating that to a byte gives 61 back — the
        // right answer for the wrong reason, on every chunk that is not
        // sparse. It is refused instead.
        assert!(
            record(&sparse_bytes, 0, false).is_err(),
            "a packed record read plainly must be refused, not truncated back into a \
             plausible free count"
        );
    }

    /// A record whose counts disagree with its masks is refused as it is
    /// decoded (#314), as the kernel's `xfs_inobt_check_irec` refuses it,
    /// and `take` cannot decrement a free count through zero.
    #[test]
    fn a_chunk_record_whose_counts_disagree_with_its_masks_is_refused() {
        let packed = |count: u8, freecount: u8, holemask: u16, free: u64| {
            let mut b = [0u8; RECORD_LEN];
            b[0..4].copy_from_slice(&128u32.to_be_bytes());
            b[4..6].copy_from_slice(&holemask.to_be_bytes());
            b[6] = count;
            b[7] = freecount;
            b[8..16].copy_from_slice(&free.to_be_bytes());
            b
        };
        // A sparse chunk: the last 16 inodes are holes, whose free bits are
        // set and do not count.
        let free = 0xffff_ffff_ffff_fff8u64;
        record(&packed(48, 45, 0xf000, free), 0, true)
            .expect("45 free of the 48 the chunk has, holes not counted");
        for (what, bytes) in [
            ("a free count above the mask's", packed(64, 63, 0, free)),
            (
                "a free count of zero beside free bits",
                packed(64, 0, 0, free),
            ),
            ("holes counted as free", packed(48, 61, 0xf000, free)),
            ("more than 64 inodes", packed(65, 61, 0, free)),
            ("fewer than four inodes", packed(3, 0, 0, 0)),
        ] {
            assert!(
                record(&bytes, 0, true).is_err(),
                "a record with {what} was accepted"
            );
        }
        let mut plain = [0u8; RECORD_LEN];
        plain[0..4].copy_from_slice(&128u32.to_be_bytes());
        plain[4..8].copy_from_slice(&62u32.to_be_bytes());
        plain[8..16].copy_from_slice(&free.to_be_bytes());
        assert!(
            record(&plain, 0, false).is_err(),
            "a plain record counting 62 free beside 61 free bits was accepted"
        );

        let mut chunk = InodeChunk {
            startino: 128,
            holemask: 0,
            count: 64,
            freecount: 0,
            free,
        };
        assert!(
            chunk.take(3).is_err(),
            "take decremented a free count of zero"
        );
    }

    /// The free bitmap and the count have to agree, and they do on a
    /// freshly formatted filesystem: three inodes in use, sixty-one free.
    #[test]
    fn the_bitmap_and_the_count_agree() {
        let chunk = InodeChunk {
            startino: 128,
            holemask: 0,
            count: 64,
            freecount: 61,
            free: 0xffff_ffff_ffff_fff8,
        };
        assert_eq!(chunk.free.count_ones(), u32::from(chunk.freecount));
        assert!(!chunk.is_free(0), "the first three are in use");
        assert!(!chunk.is_free(2));
        assert!(chunk.is_free(3));
        assert_eq!(chunk.first_free(), Some(3));
    }

    /// A hole is not a free inode. It reads as free in the bitmap and
    /// must not be handed out, which is why the mask is separate — and
    /// why the mask covers four inodes per bit rather than one.
    #[test]
    fn a_hole_is_not_a_free_inode() {
        let chunk = InodeChunk {
            startino: 128,
            // The first four inodes have no blocks behind them.
            holemask: 0b1,
            count: 60,
            freecount: 60,
            free: u64::MAX,
        };
        for n in 0..INODES_PER_HOLEMASK_BIT {
            assert!(chunk.is_free(n), "the bitmap says free");
            assert!(!chunk.exists(n), "but there is no inode there");
        }
        assert!(chunk.exists(4));
        assert_eq!(
            chunk.first_free(),
            Some(4),
            "the first inode that is both present and free"
        );
    }

    /// Each tree has its own magic in each version, and they read as
    /// their names in a hex dump.
    #[test]
    fn the_trees_are_told_apart_by_magic() {
        assert_eq!(&Which::All.magic(true).to_be_bytes(), b"IAB3");
        assert_eq!(&Which::All.magic(false).to_be_bytes(), b"IABT");
        assert_eq!(&Which::WithFreeInodes.magic(true).to_be_bytes(), b"FIB3");
        assert_eq!(&Which::WithFreeInodes.magic(false).to_be_bytes(), b"FIBT");
    }
}

// ---------------------------------------------------------------------
// Taking an inode, and giving one back
// ---------------------------------------------------------------------

/// What taking an inode did to its chunk.
///
/// Named rather than left for a caller to work out, because it decides
/// whether the free-inode tree changes membership: a chunk that still
/// has something free stays in it, and one that does not has to be
/// removed from it. Getting that wrong leaves a tree claiming free
/// inodes that are in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    /// The chunk has free inodes left, so the free-inode tree keeps it.
    ChunkStillHasFree,
    /// That was the chunk's last free inode, so it leaves the
    /// free-inode tree.
    ChunkNowFull,
}

/// What giving an inode back did to its chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Given {
    /// The chunk already had free inodes, so the free-inode tree
    /// already held it.
    ChunkAlreadyHadFree,
    /// The chunk was full, so it now joins the free-inode tree.
    ChunkWasFull,
}

impl InodeChunk {
    /// Mark inode `n` of this chunk in use.
    ///
    /// # Errors
    ///
    /// [`Error::CorruptLog`] if that inode is already in use or is a
    /// hole. Handing out an inode twice gives two files the same inode
    /// number, and handing out a hole gives a file blocks that were
    /// never allocated.
    pub fn take(&mut self, n: u8) -> Result<Taken> {
        if n >= INODES_PER_CHUNK {
            return Err(Error::CorruptLog(format!(
                "inode {n} of the chunk at {}, which holds {INODES_PER_CHUNK}",
                self.startino
            )));
        }
        if !self.exists(n) {
            return Err(Error::CorruptLog(format!(
                "inode {n} of the chunk at {} is a hole — the chunk has no blocks behind it",
                self.startino
            )));
        }
        if !self.is_free(n) {
            return Err(Error::CorruptLog(format!(
                "inode {n} of the chunk at {} is already in use",
                self.startino
            )));
        }

        // Checked, because `freecount` is a `u8` off the disk: a record
        // whose count is zero beside a free bit would wrap to 255 in a
        // release build. `record` refuses that record; this is the second
        // line, for a chunk built any other way.
        let freecount = self.freecount.checked_sub(1).ok_or_else(|| {
            Error::CorruptLog(format!(
                "inode {n} of the chunk at {} is free, but the chunk counts no free inodes",
                self.startino
            ))
        })?;
        self.free &= !(1u64 << n);
        self.freecount = freecount;
        Ok(if self.freecount == 0 {
            Taken::ChunkNowFull
        } else {
            Taken::ChunkStillHasFree
        })
    }

    /// Mark inode `n` of this chunk free again.
    ///
    /// # Errors
    ///
    /// [`Error::CorruptLog`] if that inode is already free or is a hole.
    /// Freeing one twice makes the count disagree with the bitmap, which
    /// is the disagreement every check downstream relies on.
    pub fn give_back(&mut self, n: u8) -> Result<Given> {
        if n >= INODES_PER_CHUNK {
            return Err(Error::CorruptLog(format!(
                "inode {n} of the chunk at {}, which holds {INODES_PER_CHUNK}",
                self.startino
            )));
        }
        if !self.exists(n) {
            return Err(Error::CorruptLog(format!(
                "inode {n} of the chunk at {} is a hole, so it was never in use",
                self.startino
            )));
        }
        if self.is_free(n) {
            return Err(Error::CorruptLog(format!(
                "inode {n} of the chunk at {} is already free",
                self.startino
            )));
        }

        let was_full = self.freecount == 0;
        self.free |= 1u64 << n;
        self.freecount += 1;
        Ok(if was_full {
            Given::ChunkWasFull
        } else {
            Given::ChunkAlreadyHadFree
        })
    }
}

/// Choose the inode a create should take: the lowest free one, in the
/// lowest chunk that has one.
///
/// Returns the chunk's index in `chunks` and the inode's position within
/// it, or `None` when no chunk has a free inode — which means a create
/// has to allocate a whole new chunk, and that allocates blocks as well.
///
/// # Where this policy comes from
///
/// The lowest free inode is what the kernel was observed to take: a
/// chunk whose free mask read `fc00000000000000` came back
/// `f800000000000000`, which is the lowest set bit cleared.
///
/// **Which chunk it prefers when more than one has room is not
/// established.** Every fixture has a single chunk with free inodes in
/// it, so the choice between chunks has never been observed. Lowest-first
/// is this driver's, and like the extent policy it affects layout rather
/// than correctness — any free inode produces a filesystem the kernel
/// accepts.
pub fn choose_free_inode(chunks: &[InodeChunk]) -> Option<(usize, u8)> {
    chunks
        .iter()
        .enumerate()
        .find_map(|(i, chunk)| chunk.first_free().map(|n| (i, n)))
}
